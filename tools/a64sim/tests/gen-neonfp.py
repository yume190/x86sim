#!/usr/bin/env python3
"""a64sim NEON and floating-point cases: writes an arm64 assembly file (Apple syntax) with `_run_cases(u64 *out)`.

Each case loads q1, q2, q3, x1, x2, x3 and NZCV from its input record, sets v0 = q3 and x0 = x3, runs one
instruction, and stores q0 (16 bytes), x0 and NZCV (32 bytes per case). neonfp.c prints them; the expected output
is what real arm64 hardware prints for the same binary (tests/run.sh). Fixed seed: the same file every run.

Inputs that make WebAssembly produce a NaN are left out of the operations lowered to WASM's own f32/f64 arithmetic
(scalar and vector): WASM lets an engine return any quiet NaN there (ARM returns a specific one), so those payloads are
not compared. Operations done by the soft-float helper (FMADD/FMLA, FRECPE, FRINTA, conversions to/from half,
half-precision compares...) get NaNs too.
"""
import math
import random
import struct

R = random.Random(0xA64F)
M64 = (1 << 64) - 1


def f2b(v):
    return struct.unpack("<I", struct.pack("<f", v))[0]


def d2b(v):
    return struct.unpack("<Q", struct.pack("<d", v))[0]


FINITE = [0.0, -0.0, 1.0, -1.0, 0.5, -0.5, 1.5, 2.5, -2.5, 3.75, 7.0, 1e10, -1e-10, 123456.789, 2.0 ** 31,
          -(2.0 ** 31), 2.0 ** 63, 4294967296.5, 0.1, -3.3, 1e-300, 2.0 ** -1060, 65504.0, 1e38, -1e38]
SPECIAL = [math.inf, -math.inf]
QNAN_D, QNAN_S = 0x7FF8000000000000, 0x7FC00000


def fval(single, pool):
    v = R.choice(pool)
    if R.random() < 0.3:
        v = v * R.uniform(-4, 4) if not math.isinf(v) else v
    if single:
        try:
            return f2b(v)
        except OverflowError:
            return f2b(math.copysign(math.inf, v))
    return d2b(v)


def fnan(single):
    return QNAN_S if single else QNAN_D


def ival():
    k = R.random()
    if k < 0.3:
        return R.choice([0, 1, 2, 0x7F, 0x80, 0xFF, 0x7FFF, 0x8000, 0xFFFF, 0x7FFFFFFF, 0x80000000, 0xFFFFFFFF,
                         0x7FFFFFFFFFFFFFFF, 0x8000000000000000, M64])
    if k < 0.5:
        return R.randrange(0, 256)
    return R.getrandbits(64)


def vrand():
    return R.getrandbits(128)


def vsmall_bytes(limit):
    return sum(R.randrange(0, limit) << (8 * k) for k in range(16))


INT_T = ["8b", "16b", "4h", "8h", "2s", "4s", "2d"]
ESIZE = {"b": 8, "h": 16, "s": 32, "d": 64}


def esz(t):
    return ESIZE[t[-1]]


def vfp(single, pool, nanp=0.0, nan_lanes=None):
    """a vector of 4 singles or 2 doubles from pool; lanes in nan_lanes (or with probability nanp) a quiet NaN"""
    lanes, w = (4, 32) if single else (2, 64)
    v = 0
    for j in range(lanes):
        nan = j in nan_lanes if nan_lanes is not None else R.random() < nanp
        v |= (fnan(single) if nan else fval(single, pool)) << (w * j)
    return v


def lanes_map(v, single, f):
    """f applied to every lane's bits"""
    lanes, w = (4, 32) if single else (2, 64)
    return sum(f((v >> (w * j)) & ((1 << w) - 1)) << (w * j) for j in range(lanes))


def vec_fp_case(k):
    """vector floating point (FPVector* in dynarmic's IR)"""
    q1, q2, q3, x1, x2, x3 = vrand(), vrand(), vrand(), ival(), ival(), ival()
    t = R.choice(["2s", "4s", "2d"])
    single = t != "2d"
    e = "d" if t == "2d" else "s"
    pool = FINITE + SPECIAL
    if k in (46, 47):  # arithmetic on finite numbers (no NaN can come out)
        op = R.choice(["fadd", "fsub", "fmul", "fdiv", "fmin", "fmax", "faddp", "fmul_elem"])
        a, b = vfp(single, FINITE), vfp(single, FINITE)
        if op == "fdiv":  # no zero divisor lane (a tiny double is 0 as a single): 0 / 0 is a NaN
            sm = (1 << (31 if single else 63)) - 1
            b = lanes_map(b, single, lambda x: x if x & sm else (f2b(1.0) if single else d2b(1.0)))
        if op == "fmul_elem":
            return [f"fmul v0.{t}, v1.{t}, v2.{e}[{R.randrange(0, 2 if e == 'd' else 4)}]"], a, b, q3, x1, x2, x3
        return [f"{op} v0.{t}, v1.{t}, v2.{t}"], a, b, q3, x1, x2, x3
    if k == 48:  # non-negative (sign bits cleared)
        sm = (1 << (31 if single else 63)) - 1
        return [f"fsqrt v0.{t}, v1.{t}"], lanes_map(vfp(single, FINITE + [math.inf]), single, lambda x: x & sm), q2, q3, x1, x2, x3
    if k == 49:  # a quiet NaN operand yields the other one (never both NaN in a lane)
        lanes = 4 if single else 2
        na = {j for j in range(lanes) if R.random() < 0.3}
        nb = {j for j in range(lanes) if j not in na and R.random() < 0.3}
        return [f"{R.choice(['fminnm', 'fmaxnm'])} v0.{t}, v1.{t}, v2.{t}"], vfp(single, FINITE, nan_lanes=na), \
            vfp(single, FINITE, nan_lanes=nb), q3, x1, x2, x3
    if k == 50:  # 0 x inf = 2
        a, b = vfp(single, [0.0, -0.0, math.inf, -math.inf, 1.5, -3.0]), vfp(single, [0.0, -0.0, math.inf, -math.inf, 2.5])
        return [f"fmulx v0.{t}, v1.{t}, v2.{t}"], a, b, q3, x1, x2, x3
    if k == 51:  # sign bit only: NaNs too
        return [f"{R.choice(['fabs', 'fneg'])} v0.{t}, v1.{t}"], vfp(single, pool, 0.2), q2, q3, x1, x2, x3
    if k in (52, 53):  # compares: NaN, infinities, signed zeros
        a, b = vfp(single, pool, 0.15), vfp(single, pool, 0.15)
        if R.random() < 0.3:
            b = a
        form = R.choice(["fcmeq", "fcmgt", "fcmge", "facge", "facgt", "fcmeq0", "fcmgt0", "fcmge0", "fcmlt0", "fcmle0"])
        if form.endswith("0"):
            return [f"{form[:-1]} v0.{t}, v1.{t}, #0.0"], a, b, q3, x1, x2, x3
        return [f"{form} v0.{t}, v1.{t}, v2.{t}"], a, b, q3, x1, x2, x3
    if k == 54:  # fused multiply-add (soft-float helper): NaNs and infinities allowed
        op = R.choice(["fmla", "fmls"])
        a, b, c = vfp(single, pool, 0.05), vfp(single, pool, 0.05), vfp(single, pool, 0.05)
        if R.random() < 0.3:
            return [f"{op} v0.{t}, v1.{t}, v2.{e}[{R.randrange(0, 2 if e == 'd' else 4)}]"], a, b, c, x1, x2, x3
        return [f"{op} v0.{t}, v1.{t}, v2.{t}"], a, b, c, x1, x2, x3
    if k == 55:  # estimates and steps (soft-float helper)
        if R.random() < 0.5:
            return [f"{R.choice(['frecpe', 'frsqrte'])} v0.{t}, v1.{t}"], vfp(single, pool, 0.05), q2, q3, x1, x2, x3
        return [f"{R.choice(['frecps', 'frsqrts'])} v0.{t}, v1.{t}, v2.{t}"], vfp(single, pool, 0.05), \
            vfp(single, pool, 0.05), q3, x1, x2, x3
    if k == 56:  # rounding to integral (FRINTA/FRINTX/FRINTI by the soft-float helper)
        op = R.choice(["frintn", "frintp", "frintm", "frintz", "frinta", "frintx", "frinti"])
        return [f"{op} v0.{t}, v1.{t}"], vfp(single, pool), q2, q3, x1, x2, x3
    if k == 57:  # FP -> integer, saturating; NaN -> 0
        op = R.choice(["fcvtzs", "fcvtzu", "fcvtns", "fcvtnu", "fcvtas", "fcvtau", "fcvtps", "fcvtmu"])
        fb = f", #{R.randrange(1, 33 if single else 65)}" if op in ("fcvtzs", "fcvtzu") and R.random() < 0.4 else ""
        return [f"{op} v0.{t}, v1.{t}{fb}"], vfp(single, pool, 0.1), q2, q3, x1, x2, x3
    if k == 58:  # integer -> FP
        op = R.choice(["scvtf", "ucvtf"])
        fb = f", #{R.randrange(1, 33 if single else 65)}" if R.random() < 0.4 else ""
        return [f"{op} v0.{t}, v1.{t}{fb}"], q1, q2, q3, x1, x2, x3
    if k == 59:  # width conversions: half <-> single (soft-float helper), single <-> double
        form = R.choice(["fcvtl v0.4s, v1.4h", "fcvtl2 v0.4s, v1.8h", "fcvtn v0.4h, v1.4s", "fcvtn2 v0.8h, v1.4s",
                         "fcvtl v0.2d, v1.2s", "fcvtl2 v0.2d, v1.4s", "fcvtn v0.2s, v1.2d", "fcvtn2 v0.4s, v1.2d"])
        if form.endswith("h"):  # half source: any bits
            return [form], q1, q2, q3, x1, x2, x3
        return [form], vfp(form.endswith("s"), pool), q2, q3, x1, x2, x3
    if k == 60:  # half precision lanes (FEAT_FP16): sign-bit ops, compares, multiply-add (soft-float helper)
        th = R.choice(["4h", "8h"])
        form = R.choice(["fabs", "fneg", "fcmeq", "fcmeq0", "fmla"])
        if form in ("fabs", "fneg"):
            return [f"{form} v0.{th}, v1.{th}"], q1, q2, q3, x1, x2, x3
        if form == "fcmeq0":
            return [f"fcmeq v0.{th}, v1.{th}, #0.0"], q1, q2, q3, x1, x2, x3
        if form == "fcmeq" and R.random() < 0.3:
            q2 = q1
        return [f"{form} v0.{th}, v1.{th}, v2.{th}"], q1, q2, q3, x1, x2, x3
    # k == 61: pairwise and across-lane (finite)
    form = R.choice([f"faddp {e}0, v1.2{e}", "fmaxp v0.4s, v1.4s, v2.4s", "fminnmp v0.2d, v1.2d, v2.2d",
                     "fmaxv s0, v1.4s", "fminnmv s0, v1.4s"])
    s = "s0" in form or ".4s" in form or ".2s" in form
    return [form], vfp(s, FINITE), vfp(s, FINITE), q3, x1, x2, x3


def sat_case(k):
    """saturating, halving, rounding and the other integer NEON; FPSR is cleared before and read into x0 after, so
    the cases check QC (saturation) too"""
    q1, q2, q3, x1, x2, x3 = vrand(), vrand(), vrand(), ival(), ival(), ival()
    if R.random() < 0.4:  # lanes near the limits saturate more often
        edge = [0x00, 0x01, 0x7F, 0x80, 0xFF]
        q1 = sum(R.choice(edge) << (8 * j) for j in range(16))
        q2 = sum(R.choice(edge) << (8 * j) for j in range(16))
    t = R.choice(INT_T)
    t_no2d = R.choice(INT_T[:-1])
    t_hs = R.choice(["4h", "8h", "2s", "4s"])
    r = R.choice("bhsd")

    def q(lines):
        return ["msr fpsr, xzr"] + lines + ["mrs x0, fpsr"], q1, q2, q3, x1, x2, x3

    if k == 62:
        op = R.choice(["sqadd", "uqadd", "sqsub", "uqsub"])
        if R.random() < 0.3:
            return q([f"{op} {r}0, {r}1, {r}2"])
        return q([f"{op} v0.{t}, v1.{t}, v2.{t}"])
    if k == 63:
        op = R.choice(["shadd", "uhadd", "shsub", "uhsub", "srhadd", "urhadd", "sabd", "uabd", "saba", "uaba",
                       "smaxp", "sminp", "umaxp", "uminp"])
        return q([f"{op} v0.{t_no2d}, v1.{t_no2d}, v2.{t_no2d}"])
    if k == 64:
        dst, src = R.choice([("8h", "8b"), ("4s", "4h"), ("2d", "2s")])
        op = R.choice(["sabdl", "uabdl", "sabal", "uabal", "sabdl2", "uabal2"])
        if op.endswith("2"):
            src = {"8b": "16b", "4h": "8h", "2s": "4s"}[src]
        return q([f"{op} v0.{dst}, v1.{src}, v2.{src}"])
    if k == 65:
        op = R.choice(["trn1", "trn2", "cmhs", "cmhi"])
        return q([f"{op} v0.{t}, v1.{t}, v2.{t}"])
    if k == 66:  # saturating narrow
        dst, src = R.choice([("8b", "8h"), ("4h", "4s"), ("2s", "2d")])
        op = R.choice(["sqxtn", "sqxtun", "uqxtn", "sqxtn2", "uqxtn2", "sqxtun2"])
        if op.endswith("2"):
            dst = {"8b": "16b", "4h": "8h", "2s": "4s"}[dst]
        if R.random() < 0.3:
            rd, rs = R.choice([("b", "h"), ("h", "s"), ("s", "d")])
            return q([f"{op.rstrip('2')} {rd}0, {rs}1"])
        return q([f"{op} v0.{dst}, v1.{src}"])
    if k == 67:  # narrowing shifts right (saturating, rounding)
        dst, src = R.choice([("8b", "8h"), ("4h", "4s"), ("2s", "2d")])
        op = R.choice(["sqshrn", "uqshrn", "sqrshrn", "uqrshrn", "sqshrun", "sqrshrun", "rshrn", "shrn"])
        n = R.randrange(1, {"8b": 8, "4h": 16, "2s": 32}[dst] + 1)
        return q([f"{op} v0.{dst}, v1.{src}, #{n}"])
    if k == 68:
        op = R.choice(["sqabs", "sqneg", "suqadd", "usqadd"])
        if R.random() < 0.3:
            return q([f"{op} {r}0, {r}1"])
        return q([f"{op} v0.{t}, v1.{t}"])
    if k == 69:  # saturating doubling multiplies
        op = R.choice(["sqdmulh", "sqrdmulh"])
        if R.random() < 0.3:
            rr = R.choice("hs")
            return q([f"{op} {rr}0, {rr}1, {rr}2"])
        if R.random() < 0.3:
            e = t_hs[-1]
            return q([f"{op} v0.{t_hs}, v1.{t_hs}, v2.{e}[{R.randrange(0, 4)}]"])
        return q([f"{op} v0.{t_hs}, v1.{t_hs}, v2.{t_hs}"])
    if k == 70:
        dst, src = R.choice([("4s", "4h"), ("2d", "2s")])
        op = R.choice(["sqdmull", "sqdmull2"])  # SQDMLAL / SQDMLSL: not in dynarmic's decoder (a64.inc)
        if op.endswith("2"):
            src = {"4h": "8h", "2s": "4s"}[src]
        return q([f"{op} v0.{dst}, v1.{src}, v2.{src}"])
    if k == 71:  # shifts by register: saturating and rounding (small amounts, both directions)
        w = {"b": 8, "h": 16, "s": 32, "d": 64}[t[-1]]
        q2 = sum((R.randrange(-w - 2, w + 2) & 0xff) << (8 * j) for j in range(16))
        op = R.choice(["sqshl", "uqshl", "srshl", "urshl"])  # SQRSHL / UQRSHL: not in dynarmic's decoder
        return ["msr fpsr, xzr", f"{op} v0.{t}, v1.{t}, v2.{t}", "mrs x0, fpsr"], q1, q2, q3, x1, x2, x3
    if k == 72:  # shifts by an immediate
        w = {"b": 8, "h": 16, "s": 32, "d": 64}[t[-1]]
        op = R.choice(["sqshl", "uqshl", "sqshlu", "srshr", "urshr", "srsra", "ursra"])
        n = R.randrange(0, w) if op in ("sqshl", "uqshl", "sqshlu") else R.randrange(1, w + 1)
        return q([f"{op} v0.{t}, v1.{t}, #{n}"])
    if k == 73:
        tt = R.choice(["2s", "4s"])
        return q([f"{R.choice(['urecpe', 'ursqrte'])} v0.{tt}, v1.{tt}"])
    if k == 74:  # 128-bit pair compare-and-swap on the stack: equal or not
        same = R.random() < 0.5
        return ["sub sp, sp, #16", "stp x1, x2, [sp]", "mov x4, x1" if same else "mov x4, x3", "mov x5, x2",
                "mov x6, x3", "mov x7, x1", "casp x4, x5, x6, x7, [sp]", "ldr q0, [sp]", "mov x0, x4",
                "add sp, sp, #16"], q1, q2, q3, x1, x2, x3
    if k == 75:  # data cache maintenance to the point of unification (no effect on values)
        return ["mov x9, sp", f"dc {R.choice(['cvau', 'civac', 'cvac'])}, x9", "mov x0, x1"], q1, q2, q3, x1, x2, x3
    # k == 76, 77: across-lane min/max and long adds
    op = R.choice(["smaxv", "sminv", "umaxv", "uminv", "saddlv", "uaddlv"])
    tt = R.choice(["8b", "16b", "4h", "8h", "4s"])
    reg = {"b": "b", "h": "h", "s": "s"}[tt[-1]]
    if op.endswith("lv"):
        reg = {"b": "h", "h": "s", "s": "d"}[tt[-1]]
    return q([f"{op} {reg}0, v1.{tt}"])


def gen_case():
    """(body lines, q1, q2, q3, x1, x2, x3)"""
    q1, q2, q3, x1, x2, x3 = vrand(), vrand(), vrand(), ival(), ival(), ival()
    k = R.randrange(0, 78)
    t = R.choice(INT_T)
    t_no2d = R.choice(INT_T[:-1])
    if k >= 62:
        return sat_case(k)
    if k >= 46:
        return vec_fp_case(k)
    if k == 0:
        op = R.choice(["add", "sub", "cmeq", "cmgt", "ushl", "sshl", "zip1", "zip2", "uzp1", "uzp2", "addp"])
        tt = t if op not in ("zip1", "zip2", "uzp1", "uzp2", "addp") or t != "2d" else "2d"
        return [f"{op} v0.{tt}, v1.{tt}, v2.{tt}"], q1, q2, q3, x1, x2, x3
    if k == 1:
        op = R.choice(["mul", "smin", "smax", "umin", "umax"])
        return [f"{op} v0.{t_no2d}, v1.{t_no2d}, v2.{t_no2d}"], q1, q2, q3, x1, x2, x3
    if k == 2:
        op = R.choice(["abs"])
        return [f"{op} v0.{t}, v1.{t}"], q1, q2, q3, x1, x2, x3
    if k == 3:
        op = R.choice(["and", "orr", "eor", "bic"])
        tt = R.choice(["8b", "16b"])
        return [f"{op} v0.{tt}, v1.{tt}, v2.{tt}"], q1, q2, q3, x1, x2, x3
    if k == 4:
        tt = R.choice(["8b", "16b"])
        return [f"{R.choice(['not', 'cnt', 'rbit'])} v0.{tt}, v1.{tt}"], q1, q2, q3, x1, x2, x3
    if k == 5:  # dup from a general register and from an element
        if R.random() < 0.5:
            reg = "x1" if t == "2d" else "w1"
            return [f"dup v0.{t}, {reg}"], q1, q2, q3, x1, x2, x3
        e = t[-1]
        return [f"dup v0.{t}, v1.{e}[{R.randrange(0, 128 // esz(t))}]"], q1, q2, q3, x1, x2, x3
    if k == 6:  # shifts by an immediate
        op = R.choice(["shl", "ushr", "sshr"])
        n = R.randrange(0, esz(t)) if op == "shl" else R.randrange(1, esz(t) + 1)
        return [f"{op} v0.{t}, v1.{t}, #{n}"], q1, q2, q3, x1, x2, x3
    if k == 7:
        if R.random() < 0.5:
            return [f"ext v0.16b, v1.16b, v2.16b, #{R.randrange(0, 16)}"], q1, q2, q3, x1, x2, x3
        return [f"ext v0.8b, v1.8b, v2.8b, #{R.randrange(0, 8)}"], q1, q2, q3, x1, x2, x3
    if k == 8:  # widen / narrow
        src, dst = R.choice([("8b", "8h"), ("4h", "4s"), ("2s", "2d")])
        op = R.choice(["uxtl", "sxtl", "uxtl2", "sxtl2"])
        if op.endswith("2"):
            src = {"8b": "16b", "4h": "8h", "2s": "4s"}[src]
        return [f"{op} v0.{dst}, v1.{src}"], q1, q2, q3, x1, x2, x3
    if k == 9:
        dst, src = R.choice([("8b", "8h"), ("4h", "4s"), ("2s", "2d")])
        return [f"xtn v0.{dst}, v1.{src}"], q1, q2, q3, x1, x2, x3
    if k == 10:
        dst, src = R.choice([("4h", "8b"), ("8h", "16b"), ("2s", "4h"), ("4s", "8h"), ("1d", "2s"), ("2d", "4s")])
        return [f"{R.choice(['saddlp', 'uaddlp'])} v0.{dst}, v1.{src}"], q1, q2, q3, x1, x2, x3
    if k == 11:
        dst, src = R.choice([("8h", "8b"), ("4s", "4h"), ("2d", "2s")])
        op = R.choice(["smull", "umull", "smull2", "umull2"])
        if op.endswith("2"):
            src = {"8b": "16b", "4h": "8h", "2s": "4s"}[src]
        return [f"{op} v0.{dst}, v1.{src}, v2.{src}"], q1, q2, q3, x1, x2, x3
    if k == 12:
        return [f"clz v0.{t_no2d}, v1.{t_no2d}"], q1, q2, q3, x1, x2, x3
    if k == 13:  # table lookups: indices mostly in range
        tt = R.choice(["8b", "16b"])
        form = R.choice(["tbl1", "tbl2", "tbx1", "tbx2"])
        idx = vsmall_bytes(40)
        if form == "tbl1":
            return [f"tbl v0.{tt}, {{v1.16b}}, v3.{tt}"], q1, q2, idx, x1, x2, x3
        if form == "tbl2":
            return [f"tbl v0.{tt}, {{v1.16b, v2.16b}}, v3.{tt}"], q1, q2, idx, x1, x2, x3
        if form == "tbx1":
            return [f"mov v4.16b, v3.16b", f"mov v0.16b, v2.16b", f"tbx v0.{tt}, {{v1.16b}}, v4.{tt}"], q1, q2, idx, x1, x2, x3
        return [f"mov v4.16b, v3.16b", f"mov v0.16b, v2.16b", f"tbx v0.{tt}, {{v1.16b, v2.16b}}, v4.{tt}"], q1, q2, idx, x1, x2, x3
    if k == 14:
        op, ts = R.choice([("rev16", ["8b", "16b"]), ("rev32", ["8b", "16b", "4h", "8h"]),
                           ("rev64", ["8b", "16b", "4h", "8h", "2s", "4s"])])
        tt = R.choice(ts)
        return [f"{op} v0.{tt}, v1.{tt}"], q1, q2, q3, x1, x2, x3
    if k == 15:
        form = R.choice(["pmull v0.1q, v1.1d, v2.1d", "pmull2 v0.1q, v1.2d, v2.2d", "pmul v0.16b, v1.16b, v2.16b",
                         "pmull v0.8h, v1.8b, v2.8b", "pmull2 v0.8h, v1.16b, v2.16b"])
        return [form], q1, q2, q3, x1, x2, x3
    if k == 16:
        form = R.choice(["aese v0.16b, v1.16b", "aesd v0.16b, v1.16b", "aesmc v0.16b, v1.16b", "aesimc v0.16b, v1.16b"])
        return [form], q1, q2, q3, x1, x2, x3
    if k == 17:
        form = R.choice(["sha256h q0, q1, v2.4s", "sha256h2 q0, q1, v2.4s", "sha256su0 v0.4s, v1.4s",
                         "sha256su1 v0.4s, v1.4s, v2.4s"])
        return [form], q1, q2, q3, x1, x2, x3
    if k == 18:
        op = R.choice(["crc32b", "crc32h", "crc32w", "crc32x", "crc32cb", "crc32ch", "crc32cw", "crc32cx"])
        return [f"{op} w0, w1, {'x2' if op.endswith('x') else 'w2'}"], q1, q2, q3, x1, x2, x3
    if k == 19:
        reg, tt = R.choice([("b", "8b"), ("b", "16b"), ("h", "4h"), ("h", "8h"), ("s", "4s")])
        return [f"addv {reg}0, v1.{tt}"], q1, q2, q3, x1, x2, x3

    # ---- scalar floating point
    single = R.random() < 0.5
    r = "s" if single else "d"
    w = 32 if single else 64
    mask = (1 << w) - 1
    fv = lambda pool=FINITE: fval(single, pool)
    if k in (20, 21):  # arithmetic on finite numbers (no NaN can come out)
        op = R.choice(["fadd", "fsub", "fmul", "fdiv", "fmin", "fmax"])
        a, b = fv(), fv()
        if op == "fdiv":
            while (b & (mask >> 1)) == 0:
                b = fv()
        return [f"{op} {r}0, {r}1, {r}2"], a, b, q3, x1, x2, x3
    if k == 22:
        a = fv() & (mask >> 1)  # non-negative
        return [f"fsqrt {r}0, {r}1"], a, q2, q3, x1, x2, x3
    if k == 23:  # a quiet NaN operand yields the other one
        op = R.choice(["fminnm", "fmaxnm"])
        a, b = fv(), fv()
        if R.random() < 0.3:
            a = fnan(single)
        elif R.random() < 0.3:
            b = fnan(single)
        return [f"{op} {r}0, {r}1, {r}2"], a, b, q3, x1, x2, x3
    if k == 24:  # 0 x inf = 2
        pool = FINITE + SPECIAL
        a, b = fv(pool), fv(pool)
        if math.isinf(struct.unpack("<f" if single else "<d", struct.pack("<I" if single else "<Q", a))[0]):
            b = fv([0.0, -0.0, 1.5])
        return [f"fmulx {r}0, {r}1, {r}2"], a, b, q3, x1, x2, x3
    if k == 25:  # fused (soft-float helper): NaNs and infinities allowed
        pool = FINITE + SPECIAL
        op = R.choice(["fmadd", "fmsub", "fnmadd", "fnmsub"])
        a, b, c = fv(pool), fv(pool), fv(pool)
        if R.random() < 0.1:
            c = fnan(single)
        return [f"{op} {r}0, {r}1, {r}2, {r}3"], a, b, c, x1, x2, x3
    if k == 26:
        op = R.choice(["fabs", "fneg"])
        a = fv(FINITE + SPECIAL) if R.random() < 0.9 else fnan(single)
        return [f"{op} {r}0, {r}1"], a, q2, q3, x1, x2, x3
    if k == 27:  # compares: NaN, infinities, signed zeros
        pool = FINITE + SPECIAL
        a, b = fv(pool), fv(pool)
        if R.random() < 0.2:
            b = a
        if R.random() < 0.15:
            a = fnan(single)
        return [f"{R.choice(['fcmp', 'fcmpe'])} {r}1, {r}2", "mov x0, #0"], a, b, q3, x1, x2, x3
    if k == 28:  # rounding to integral (FRINTA/FRINTX by the soft-float helper)
        a = fv(FINITE + SPECIAL)
        return [f"{R.choice(['frintn', 'frintp', 'frintm', 'frintz', 'frinta', 'frintx', 'frinti'])} {r}0, {r}1"], a, q2, q3, x1, x2, x3
    if k == 29:  # single <-> double (no NaN: payload)
        if single:
            return ["fcvt d0, s1"], fval(True, FINITE + SPECIAL), q2, q3, x1, x2, x3
        return ["fcvt s0, d1"], fval(False, FINITE + SPECIAL), q2, q3, x1, x2, x3
    if k == 30:  # half precision (soft-float helper)
        form = R.choice(["fcvt h0, s1", "fcvt h0, d1", "fcvt s0, h1", "fcvt d0, h1"])
        if form.endswith("h1"):
            a = R.getrandbits(16)
        else:
            a = fval(form.endswith("s1"), FINITE + SPECIAL)
        return [form], a, q2, q3, x1, x2, x3
    if k in (31, 32):  # FP -> integer, saturating; NaN -> 0
        op = R.choice(["fcvtzs", "fcvtzu", "fcvtas", "fcvtau", "fcvtns", "fcvtnu", "fcvtps", "fcvtpu", "fcvtms", "fcvtmu"])
        dst = R.choice(["w0", "x0"])
        a = fv(FINITE + SPECIAL) if R.random() < 0.9 else fnan(single)
        fb = ""
        if op in ("fcvtzs", "fcvtzu") and R.random() < 0.4:
            fb = f", #{R.randrange(1, 33 if dst == 'w0' else 65)}"
        return [f"{op} {dst}, {r}1{fb}"], a, q2, q3, x1, x2, x3
    if k in (33, 34):  # integer -> FP
        op = R.choice(["scvtf", "ucvtf"])
        src = R.choice(["w1", "x1"])
        fb = f", #{R.randrange(1, 33 if src == 'w1' else 65)}" if R.random() < 0.4 else ""
        return [f"{op} {r}0, {src}{fb}"], q1, q2, q3, x1, x2, x3
    if k == 35:  # estimates and Newton steps (soft-float helper)
        pool = FINITE + SPECIAL
        op = R.choice(["frecpe", "frsqrte", "frecpx"])
        a = fv(pool)
        return [f"{op} {r}0, {r}1"], a, q2, q3, x1, x2, x3
    if k == 36:
        op = R.choice(["frecps", "frsqrts"])
        return [f"{op} {r}0, {r}1, {r}2"], fv(FINITE + SPECIAL), fv(FINITE + SPECIAL), q3, x1, x2, x3
    # ---- more integer vector (weighted)
    if k in (37, 38):
        op = R.choice(["add", "sub", "cmeq", "cmgt", "smin", "umax", "ushl", "sshl", "uzp1", "zip2", "addp"])
        tt = t_no2d if op in ("smin", "umax") else t
        return [f"{op} v0.{tt}, v1.{tt}, v2.{tt}"], q1, q2, q3, x1, x2, x3
    if k == 39:  # small shift amounts in ushl/sshl (the right-shift half)
        q2 = sum((R.randrange(-70, 70) & 0xff) << (8 * j) for j in range(16))
        op = R.choice(["ushl", "sshl"])
        return [f"{op} v0.{t}, v1.{t}, v2.{t}"], q1, q2, q3, x1, x2, x3
    if k == 40:  # 64-bit (D register) forms that zero the upper half
        op = R.choice(["add", "uzp1", "uzp2", "zip1", "zip2", "addp", "cmgt"])
        tt = R.choice(["8b", "4h", "2s"])
        return [f"{op} v0.{tt}, v1.{tt}, v2.{tt}"], q1, q2, q3, x1, x2, x3
    if k == 41:
        return [f"dup v0.{t}, v1.{t[-1]}[0]", f"add v0.{t}, v0.{t}, v2.{t}"], q1, q2, q3, x1, x2, x3
    if k == 42:  # vector compare with zero / move between lanes
        return [f"ins v0.{t[-1]}[{R.randrange(0, 128 // esz(t))}], v1.{t[-1]}[{R.randrange(0, 128 // esz(t))}]"], q1, q2, q3, x1, x2, x3
    if k == 43:
        return [f"umov {'x0' if t[-1] == 'd' else 'w0'}, v1.{t[-1]}[{R.randrange(0, 128 // esz(t))}]"], q1, q2, q3, x1, x2, x3
    if k == 44:
        return [f"movi v0.{R.choice(['16b', '8b'])}, #{R.randrange(0, 256)}"], q1, q2, q3, x1, x2, x3
    return [f"cmeq v0.{t}, v1.{t}, #0"], q1, q2, q3, x1, x2, x3


def main(n=4000):
    out = ["// generated by gen-neonfp.py: do not edit", ".section __DATA,__data", ".p2align 4", "_inputs:"]
    cases = []
    for _ in range(n):
        body, q1, q2, q3, x1, x2, x3 = gen_case()
        nzcv = R.randrange(0, 16) << 28
        for q in (q1, q2, q3):
            out.append("  .quad 0x%x, 0x%x" % (q & M64, (q >> 64) & M64))
        out.append("  .quad 0x%x, 0x%x, 0x%x, 0x%x" % (x1 & M64, x2 & M64, x3 & M64, nzcv))
        cases.append(body)
    out += [".text", ".globl _run_cases", ".p2align 2", "_run_cases:",
            "  stp x29, x30, [sp, #-32]!", "  stp x27, x28, [sp, #16]", "  mov x28, x0",
            "  adrp x27, _inputs@PAGE", "  add x27, x27, _inputs@PAGEOFF"]
    for i, body in enumerate(cases):
        out += ["  // case %d" % i, "  ldp q1, q2, [x27], #32", "  ldr q3, [x27], #16", "  ldp x1, x2, [x27], #16",
                "  ldp x3, x12, [x27], #16", "  msr nzcv, x12", "  mov v0.16b, v3.16b", "  mov x0, x3"]
        out += ["  " + line for line in body]
        out += ["  mrs x12, nzcv", "  str q0, [x28], #16", "  stp x0, x12, [x28], #16"]
    out += ["  mov x0, #%d" % n, "  ldp x27, x28, [sp, #16]", "  ldp x29, x30, [sp], #32", "  ret"]
    print("\n".join(out))


if __name__ == "__main__":
    main()
