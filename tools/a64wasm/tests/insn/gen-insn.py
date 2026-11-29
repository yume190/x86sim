#!/usr/bin/env python3
"""a64wasm instruction-semantics cases: writes an arm64 assembly file (Apple syntax) with `_run_cases(u64 *out)`.

Every case loads x1, x2, x3 and NZCV from its input record, runs one instruction (or a short branch/memory sequence)
and stores x0 and NZCV to out[2k], out[2k+1]. insn_main.c prints them. The expected values are whatever real arm64
hardware produces: run the same Mach-O natively on an arm64 Mac (tests/run-tests.sh does) and compare.
Fixed seed: the same file every run.
"""
import random

R = random.Random(0xA64)
EDGE = [0, 1, 2, 0x7F, 0x80, 0xFF, 0x7FFF, 0x8000, 0xFFFF, 0x7FFFFFFF, 0x80000000, 0xFFFFFFFF, 0x100000000,
        0x7FFFFFFFFFFFFFFF, 0x8000000000000000, 0xFFFFFFFFFFFFFFFF, 0xFFFFFFFFFFFFFFFE, 0x123456789ABCDEF0]
CONDS = ["eq", "ne", "cs", "cc", "mi", "pl", "vs", "vc", "hi", "ls", "ge", "lt", "gt", "le", "al"]


def val():
    k = R.random()
    if k < 0.3:
        return R.choice(EDGE)
    if k < 0.45:
        return R.randrange(0, 64)
    if k < 0.6:
        return (-R.randrange(1, 1000)) & (2**64 - 1)
    return R.getrandbits(64)


def logical_imm(width):
    """A random valid bitmask immediate (DecodeBitMasks) for a width-bit operation."""
    while True:
        esize = R.choice([2, 4, 8, 16, 32] + ([64] if width == 64 else []))
        ones = R.randrange(1, esize)
        rot = R.randrange(0, esize)
        e = (1 << ones) - 1
        e = ((e >> rot) | (e << (esize - rot))) & ((1 << esize) - 1)
        v = 0
        for i in range(0, width, esize):
            v |= e << i
        if v not in (0, (1 << width) - 1):
            return v


def reg(w, n):
    return ("w" if w == 32 else "x") + str(n)


def shift(w, allow_ror=False):
    kinds = ["lsl", "lsr", "asr"] + (["ror"] if allow_ror else [])
    if R.random() < 0.3:
        return ""
    return ", %s #%d" % (R.choice(kinds), R.randrange(0, w))


def gen_case():
    w = R.choice([32, 64])
    d, a, b, c = reg(w, 0), reg(w, 1), reg(w, 2), reg(w, 3)
    k = R.randrange(0, 22)
    if k == 0:
        return ["%s %s, %s, %s%s" % (R.choice(["add", "adds", "sub", "subs"]), d, a, b, shift(w))]
    if k == 1:
        imm = R.randrange(0, 4096)
        sh = ", lsl #12" if R.random() < 0.3 else ""
        return ["%s %s, %s, #%d%s" % (R.choice(["add", "adds", "sub", "subs"]), d, a, imm, sh)]
    if k == 2:
        ext = R.choice(["uxtb", "uxth", "uxtw", "uxtx", "sxtb", "sxth", "sxtw", "sxtx"])
        src = "x2" if ext.endswith("x") and w == 64 else "w2"
        return ["%s %s, %s, %s, %s #%d" % (R.choice(["add", "adds", "sub", "subs"]), d, a, src, ext, R.randrange(0, 5))]
    if k == 3:
        return ["%s %s, %s, %s" % (R.choice(["adc", "adcs", "sbc", "sbcs"]), d, a, b)]
    if k == 4:
        op = R.choice(["and", "orr", "eor", "bic", "orn", "eon", "ands", "bics"])
        return ["%s %s, %s, %s%s" % (op, d, a, b, shift(w, True))]
    if k == 5:
        op = R.choice(["and", "orr", "eor", "ands"])
        return ["%s %s, %s, #0x%x" % (op, d, a, logical_imm(w))]
    if k == 6:
        return ["%s %s, %s, %s" % (R.choice(["lslv", "lsrv", "asrv", "rorv"]), d, a, b)]
    if k == 7:
        if R.random() < 0.5:
            return ["%s %s, %s, %s, %s" % (R.choice(["madd", "msub"]), d, a, b, c)]
        return ["%s %s, %s, %s" % (R.choice(["mul", "mneg"]), d, a, b)]
    if k == 8:
        op = R.choice(["smulh", "umulh", "smaddl", "umaddl", "smsubl", "umsubl"])
        if op in ("smulh", "umulh"):
            return ["%s x0, x1, x2" % op]
        return ["%s x0, w1, w2, x3" % op]
    if k == 9:
        return ["%s %s, %s, %s" % (R.choice(["udiv", "sdiv"]), d, a, b)]
    if k == 10:
        return ["%s %s, %s, %s, %s" % (R.choice(["csel", "csinc", "csinv", "csneg"]), d, a, b, R.choice(CONDS))]
    if k == 11:
        op = R.choice(["ccmp", "ccmn"])
        rhs = b if R.random() < 0.5 else "#%d" % R.randrange(0, 32)
        return ["%s %s, %s, #%d, %s" % (op, a, rhs, R.randrange(0, 16), R.choice(CONDS))]
    if k == 12:
        op = R.choice(["cmp", "cmn", "tst"])
        return ["%s %s, %s%s" % (op, a, b, shift(w, op == "tst"))]
    if k == 13:
        lsb = R.randrange(0, w)
        width = R.randrange(1, w - lsb + 1)
        op = R.choice(["ubfx", "sbfx", "bfi", "bfxil", "ubfiz", "sbfiz"])
        pre = ["mov x0, x3"] if op in ("bfi", "bfxil") else []
        return pre + ["%s %s, %s, #%d, #%d" % (op, d, a, lsb, width)]
    if k == 14:
        return ["%s %s, %s, #%d" % (R.choice(["lsl", "lsr", "asr", "ror"]), d, a, R.randrange(0, w))]
    if k == 15:
        return ["extr %s, %s, %s, #%d" % (d, a, b, R.randrange(0, w))]
    if k == 16:
        ops = ["clz", "cls", "rbit", "rev", "rev16"] + (["rev32"] if w == 64 else [])
        return ["%s %s, %s" % (R.choice(ops), d, a)]
    if k == 17:
        hw = R.randrange(0, w // 16) * 16
        op = R.choice(["movz", "movn", "movk"])
        pre = ["mov x0, x3"] if op == "movk" else []
        return pre + ["%s %s, #%d, lsl #%d" % (op, d, R.randrange(0, 65536), hw)]
    if k == 18:  # conditional branches: x0 = 1 taken, 2 not taken
        form = R.randrange(0, 3)
        if form == 0:
            br = "b.%s 1f" % R.choice(CONDS)
        elif form == 1:
            br = "%s %s, 1f" % (R.choice(["cbz", "cbnz"]), a)
        else:
            br = "%s x1, #%d, 1f" % (R.choice(["tbz", "tbnz"]), R.randrange(0, 64))
        return ["mov x0, #1", br, "mov x0, #2", "1:"]
    if k == 19:  # a store then a load through a scratch buffer (x9): widths, sign/zero extension, offsets
        st, st_reg, ld, ld_reg, size = R.choice([
            ("strb", "w1", "ldrb", "w0", 1), ("strb", "w1", "ldrsb", "w0", 1), ("strb", "w1", "ldrsb", "x0", 1),
            ("strh", "w1", "ldrh", "w0", 2), ("strh", "w1", "ldrsh", "w0", 2), ("strh", "w1", "ldrsh", "x0", 2),
            ("str", "w1", "ldr", "w0", 4), ("str", "w1", "ldrsw", "x0", 4), ("str", "x1", "ldr", "x0", 8)])
        off = R.randrange(0, 8) * size
        return ["adrp x9, _scratch@PAGE", "add x9, x9, _scratch@PAGEOFF", "stp xzr, xzr, [x9, #%d]" % (off & ~15),
                "%s %s, [x9, #%d]" % (st, st_reg, off), "%s %s, [x9, #%d]" % (ld, ld_reg, off)]
    if k == 20:  # pre/post-index writeback and pairs: x0 = loaded sum ^ (base delta << 56)
        mode = R.choice(["pre", "post", "pair"])
        base = ["adrp x9, _scratch@PAGE", "add x9, x9, _scratch@PAGEOFF", "add x9, x9, #64", "mov x10, x9",
                "stp x1, x2, [x9, #-16]", "stp x3, x1, [x9]"]
        if mode == "pre":
            body = ["ldr x0, [x9, #-8]!"]
        elif mode == "post":
            body = ["ldr x0, [x9], #8"]
        else:
            body = ["ldp x0, x11, [x9, #-16]", "eor x0, x0, x11, ror #7"]
        return base + body + ["sub x10, x9, x10", "eor x0, x0, x10, lsl #56"]
    # k == 21: cset/csetm/cinc via flag-setting compare sequences
    return ["cmp %s, %s" % (a, b), "%s %s, %s" % (R.choice(["cset", "csetm"]), d, R.choice(CONDS[:-1]))]


def main(n=1500):
    out = []
    out.append("// generated by gen-insn.py: do not edit")
    out.append(".section __DATA,__data")
    out.append(".p2align 4")
    out.append("_scratch: .space 256")
    out.append(".p2align 3")
    out.append("_inputs:")
    cases = []
    for i in range(n):
        x1, x2, x3 = val(), val(), val()
        nzcv = R.randrange(0, 16) << 28
        out.append("  .quad 0x%x, 0x%x, 0x%x, 0x%x" % (x1, x2, x3, nzcv))
        cases.append(gen_case())
    out.append(".text")
    out.append(".globl _run_cases")
    out.append(".p2align 2")
    out.append("_run_cases:")
    out.append("  stp x29, x30, [sp, #-32]!")
    out.append("  stp x27, x28, [sp, #16]")
    out.append("  mov x28, x0")
    out.append("  adrp x27, _inputs@PAGE")
    out.append("  add x27, x27, _inputs@PAGEOFF")
    for i, body in enumerate(cases):
        out.append("  // case %d" % i)
        out.append("  ldp x1, x2, [x27], #16")
        out.append("  ldp x3, x12, [x27], #16")
        out.append("  msr nzcv, x12")
        out.append("  mov x0, #0x5a5a")
        for line in body:
            out.append("  " + line if not line.endswith(":") else line)
        out.append("  mrs x12, nzcv")
        out.append("  stp x0, x12, [x28], #16")
    out.append("  mov x0, #%d" % n)
    out.append("  ldp x27, x28, [sp, #16]")
    out.append("  ldp x29, x30, [sp], #32")
    out.append("  ret")
    print("\n".join(out))


if __name__ == "__main__":
    main()
