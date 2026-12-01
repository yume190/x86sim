// Native comparison for the kernel interfaces reached by backboardd's early initialization.
#include <dlfcn.h>
#include <mach/mach.h>
#include <mach/mach_time.h>
#include <mach/arm/thread_status.h>
#include <pthread.h>
#include <pthread/stack_np.h>
#include <spawn.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;
static mach_port_t (*timer_create)(void);
static kern_return_t (*timer_arm)(mach_port_t, uint64_t);
static kern_return_t (*timer_cancel)(mach_port_t, uint64_t *);
static kern_return_t (*timer_destroy)(mach_port_t);
static mach_port_t (*special_reply)(void);
static kern_return_t (*special_destruct)(mach_port_t, int);
static kern_return_t destroy_result;

static void *destroy_reply(void *arg) {
    pthread_setname_np("reply-destroy");
    usleep(30000);
    destroy_result = special_destruct(*(mach_port_t *)arg, 1);
    return NULL;
}

int main(int argc, char **argv) {
    if (argc > 1) return setsid() == getpid() ? 9 : 10;
    timer_create = dlsym(RTLD_DEFAULT, "mk_timer_create");
    timer_arm = dlsym(RTLD_DEFAULT, "mk_timer_arm");
    timer_cancel = dlsym(RTLD_DEFAULT, "mk_timer_cancel");
    timer_destroy = dlsym(RTLD_DEFAULT, "mk_timer_destroy");
    special_reply = dlsym(RTLD_DEFAULT, "thread_get_special_reply_port");
    special_destruct = dlsym(RTLD_DEFAULT, "thread_destruct_special_reply_port");
    if (!timer_create || !timer_arm || !timer_cancel || !timer_destroy || !special_reply || !special_destruct) return 2;
    int set = pthread_setname_np("launchops");
    char name[64] = {0};
    int get = pthread_getname_np(pthread_self(), name, sizeof name);
    printf("thread name: set=%d get=%d name=%s\n", set, get, name);
    char tiny[2] = {0};
    get = pthread_getname_np(pthread_self(), tiny, sizeof tiny);
    printf("thread name short: get=%d truncated=%d\n", get, tiny[0] == 'l' && tiny[1] == 0);
    int policy = -1;
    struct sched_param param = {0};
    int sched = pthread_getschedparam(pthread_self(), &policy, &param);
    printf("thread sched: get=%d policy=%d priority=%d\n", sched, policy, param.sched_priority);
    printf("thread sched set: %d\n", pthread_setschedparam(pthread_self(), policy, &param));
    uintptr_t frame[] = {0x12345000, 0x56789000}, retaddr = 0;
    uintptr_t next = pthread_stack_frame_decode_np((uintptr_t)frame, &retaddr);
    printf("frame: next=%d retaddr=%d\n", next == frame[0], retaddr == frame[1]);
    thread_act_array_t threads = NULL;
    mach_msg_type_number_t count = 0;
    kern_return_t kr = task_threads(mach_task_self(), &threads, &count);
    mach_port_t self = mach_thread_self();
    int found = 0;
    for (unsigned i = 0; i < count; i++) {
        found |= threads[i] == self;
        mach_port_deallocate(mach_task_self(), threads[i]);
    }
    printf("task threads: kr=%d found_self=%d\n", kr, found);
    vm_deallocate(mach_task_self(), (vm_address_t)threads, count * sizeof *threads);
    arm_thread_state64_t state = {0};
    mach_msg_type_number_t state_count = ARM_THREAD_STATE64_COUNT;
    kr = thread_get_state(self, ARM_THREAD_STATE64, (thread_state_t)&state, &state_count);
    printf("thread state64: kr=%d count=%u sp=%d pc=%d\n", kr, state_count, arm_thread_state64_get_sp(state) != 0, arm_thread_state64_get_pc(state) != 0);
    arm_unified_thread_state_t unified = {0};
    state_count = ARM_UNIFIED_THREAD_STATE_COUNT;
    kr = thread_get_state(self, ARM_UNIFIED_THREAD_STATE, (thread_state_t)&unified, &state_count);
    printf("thread unified: kr=%d count=%u flavor=%u words=%u\n", kr, state_count, unified.ash.flavor, unified.ash.count);
    arm_neon_state64_t neon = {0};
    state_count = ARM_NEON_STATE64_COUNT;
    kr = thread_get_state(self, ARM_NEON_STATE64, (thread_state_t)&neon, &state_count);
    printf("thread neon: kr=%d count=%u\n", kr, state_count);
    state_count = 0;
    kr = thread_get_state(self, ARM_THREAD_STATE64, (thread_state_t)&state, &state_count);
    printf("thread state short: kr=%d count=%u\n", kr, state_count);
    mach_port_deallocate(mach_task_self(), self);
    mach_port_t taskname = MACH_PORT_NULL;
    mach_port_t bootstrap = MACH_PORT_NULL, again = MACH_PORT_NULL;
    task_get_special_port(mach_task_self(), TASK_BOOTSTRAP_PORT, &bootstrap);
    mach_port_urefs_t before = 0, after = 0;
    mach_port_get_refs(mach_task_self(), bootstrap, MACH_PORT_RIGHT_SEND, &before);
    task_get_special_port(mach_task_self(), TASK_BOOTSTRAP_PORT, &again);
    mach_port_get_refs(mach_task_self(), bootstrap, MACH_PORT_RIGHT_SEND, &after);
    printf("bootstrap copies: same=%d refs=%d\n", bootstrap == again, after == before + 1);
    mach_port_deallocate(mach_task_self(), bootstrap);
    mach_port_deallocate(mach_task_self(), again);
    kr = task_name_for_pid(mach_task_self(), getpid(), &taskname);
    audit_token_t audit = {0};
    count = TASK_AUDIT_TOKEN_COUNT;
    kern_return_t info = task_info(taskname, TASK_AUDIT_TOKEN, (task_info_t)&audit, &count);
    printf("task name: kr=%d valid=%d audit=%d pid=%d\n", kr, MACH_PORT_VALID(taskname), info, audit.val[5] == (unsigned)getpid());
    // one task-name port per task: a second lookup names the same port with one more reference (backboardd matches
    // CoreAnimation's context owner against its HID clients by this name)
    mach_port_t taskname2 = MACH_PORT_NULL;
    mach_port_get_refs(mach_task_self(), taskname, MACH_PORT_RIGHT_SEND, &before);
    kr = task_name_for_pid(mach_task_self(), getpid(), &taskname2);
    mach_port_get_refs(mach_task_self(), taskname, MACH_PORT_RIGHT_SEND, &after);
    printf("task name again: kr=%d same=%d refs=%d\n", kr, taskname2 == taskname, after == before + 1);
    mach_port_deallocate(mach_task_self(), taskname2);
    mach_port_deallocate(mach_task_self(), taskname);
    mach_port_t timer = timer_create();
    printf("timer create: valid=%d\n", MACH_PORT_VALID(timer));
    mach_timebase_info_data_t tb;
    mach_timebase_info(&tb);
    uint64_t interval = 30000000ull * tb.denom / tb.numer;
    uint64_t at = mach_absolute_time() + interval;
    printf("timer arm: %d\n", timer_arm(timer, at));
    struct { mach_msg_header_t h; uint64_t unused[3]; mach_msg_max_trailer_t trailer; } msg = {0};
    kr = mach_msg(&msg.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof msg, timer, 2000, MACH_PORT_NULL);
    printf("timer receive: kr=%d size=%u id=%d local=%d\n", kr, msg.h.msgh_size, msg.h.msgh_id, msg.h.msgh_local_port == timer);
    at = mach_absolute_time() + 20 * interval;
    timer_arm(timer, at);
    uint64_t canceled = 0;
    kr = timer_cancel(timer, &canceled);
    printf("timer cancel: kr=%d armed=%d\n", kr, canceled != 0);
    memset(&msg, 0, sizeof msg);
    kr = mach_msg(&msg.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof msg, timer, 10, MACH_PORT_NULL);
    printf("timer canceled receive: %x\n", kr);
    printf("timer destroy: %d\n", timer_destroy(timer));
    mach_port_t reply = special_reply();
    pthread_t worker;
    pthread_create(&worker, NULL, destroy_reply, &reply);
    kr = mach_msg(&msg.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof msg, reply, 2000, MACH_PORT_NULL);
    pthread_join(worker, NULL);
    printf("reply destruction: destroy=%d receive=%x\n", destroy_result, kr);
    char *args[] = {argv[0], "session", NULL};
    pid_t pid = 0;
    int spawn = posix_spawn(&pid, argv[0], NULL, NULL, args, environ);
    int status = 0;
    if (spawn == 0) waitpid(pid, &status, 0);
    printf("new session: spawn=%d exited=%d status=%d\n", spawn, WIFEXITED(status), WEXITSTATUS(status));
    return 0;
}
