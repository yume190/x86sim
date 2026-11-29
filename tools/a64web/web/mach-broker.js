// The supervisor owns IPC state. A guest transaction holds the same FIFO lock as process lifecycle changes,
// so descriptor copyin/copyout can use that guest's memory without exposing a partially updated namespace.
import { Mach } from './mach.js';

export class MachBroker {
  constructor(wakePid) {
    this.core = new Mach({ pid: 4242 }); // Lifecycle operations never access guest memory or thread state.
    this.wakePid = wakePid;
    this.tail = Promise.resolve();
    this.transaction = null;
  }

  async acquire() {
    const previous = this.tail;
    let release;
    this.tail = new Promise((resolve) => { release = resolve; });
    await previous;
    return release;
  }

  flush(rung = this.core.rung) {
    for (const pid of new Set(rung)) this.wakePid(pid);
    this.core.rung.clear();
  }

  // The returned state remains exclusively owned by this PID until its matching commit arrives.
  async begin(pid) {
    const release = await this.acquire();
    try {
      this.core.rung.clear();
      this.core.initializeTask(pid);
      this.transaction = { pid, release };
      return this.core.exportState();
    } catch (error) {
      release();
      throw error;
    }
  }

  async commit(pid, { state, rung }) {
    const transaction = this.transaction;
    if (!transaction || transaction.pid !== pid) throw new Error(`Mach commit without transaction for PID ${pid}`);
    try {
      this.core.importState(state);
      this.flush(rung);
    } finally {
      this.transaction = null;
      transaction.release();
    }
  }

  async withCore(fn) {
    const release = await this.acquire();
    try {
      this.core.rung.clear();
      fn(this.core);
      this.flush();
    } finally {
      release();
    }
  }

  async inherit(parent, child, bootName = 0x603) {
    await this.withCore((core) => {
      core.initializeTask(parent);
      core.enter(child);
      core.inheritSend(parent, bootName, 0x603);
      core.initializeTask(child);
      core.inheritRegistered(parent, child);
    });
  }

  async exec(pid, bootName = 0x603) {
    await this.withCore((core) => {
      core.initializeTask(pid);
      if (bootName !== 0x603) core.inheritSend(pid, bootName, 0x603);
    });
  }

  async exit(pid) {
    await this.withCore((core) => core.destroySpace(pid));
  }
}
