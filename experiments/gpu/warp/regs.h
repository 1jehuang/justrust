// One lowering lane. 256 words of code/literals, then 434 scratch words.
// Return the text size, or 0 on invalid IR or pressure. The instruction
// offsets fit in the unused upper bits of each opcode, not its u32 operand.
static inline uint lower(local uint *ir, uint count, local uint *tape) {
    if (!count || count > MAX_OPS) return 0;
    local uint *slot = tape + 256, *stack = slot + 32;
    local uint *last = stack + 16, *loc = last + MAX_OPS + 1;
    uint depth = 0, fresh = 1, pool = 256, n = 0;
    uint bytes = X64_ENTER;
    slot[0] = 0; last[0] = 0; loc[0] = 0; // input

    // SSA names are 1-based IR positions. Loads and stores are aliases.
    // Code grows up, literals down. Together they occupy <= count words.
    for (uint i = 1; i <= count; ++i) {
        uint op = ir[2*i-2], arg = ir[2*i-1];
        if (op == IMM || op == LOAD) {
            if (depth == 16 || (op == LOAD && arg >= fresh)) return 0;
            if (op == IMM) {
                loc[i] = --pool;
                tape[pool] = arg;
            }
            stack[depth++] = op == IMM ? i : slot[arg];
        } else if (op == STORE) {
            if (!depth || fresh == 32 || arg != fresh) return 0;
            slot[fresh++] = stack[--depth];
        } else {
            if (op < ADD || op > NOT || arg || depth < (op == NOT ? 1u : 2u)) return 0;
            uint b = stack[--depth], a = op == NOT ? b : stack[--depth];
            last[a] = i; last[b] = i; last[i] = 0;
            tape[++n] = op | (i << 8) | (a << 16) | (b << 24);
            stack[depth++] = i;
        }
        ir[2*i-2] = op | (bytes << 8);
        bytes += x64_size(op);
    }
    if (depth != 1) return 0;
    last[stack[0]] = count + 1;

    // Recycle sources at last use, before assigning the destination.
    // A dead result can be discarded (dst 8), never its fault check.
    uint busy = last[0] != 0;
    for (uint j = 1; j <= n; ++j) {
        uint w = tape[j], i = (w >> 8) & 255, a = (w >> 16) & 255, b = w >> 24;
        uint x = loc[a], y = loc[b], dst = 0;
        if (x < 8 && last[a] == i) busy &= ~(1u << x);
        if (y < 8 && last[b] == i) busy &= ~(1u << y);
        if (last[i]) {
            while (dst < 8 && (busy & (1u << dst))) ++dst;
            if (dst == 8) return 0;
            busy |= 1u << dst;
            loc[i] = dst;
        } else dst = 8;
        tape[j] = (w & 15) | (dst << 4) | (x << 8) | (y << 16);
    }
    tape[0] = n | (loc[stack[0]] << 8);
    return bytes + X64_RET;
}

// Only read a successfully lowered tape after the workgroup barrier.
// Operand bytes 0..7 select registers, others index the literal pool.
static inline uint evaluate(local const uint *tape, uint input, uint *fault) {
    uint r[8] = {input};
    uint head = tape[0], n = head & 255, out = (head >> 8) & 255;
#define WREG_READ(i) ((i) < 8 ? r[i] : tape[i])
    for (uint j = 1; j <= n; ++j) {
        uint w = tape[j], dst = (w >> 4) & 15, x = (w >> 8) & 255, y = (w >> 16) & 255;
        uint a = WREG_READ(x), b = WREG_READ(y), v;
        switch (w & 15) {
        case ADD: v = a + b; if (v < a) *fault = 1; break;
        case SUB: v = a - b; if (a < b) *fault = 1; break;
        case MUL: v = a * b; if (mul_hi(a, b)) *fault = 1; break;
        case AND: v = a & b; break;
        case OR:  v = a | b; break;
        case XOR: v = a ^ b; break;
        case SHL: v = a << (b & 31); if (b >= 32) *fault = 1; break;
        case SHR: v = a >> (b & 31); if (b >= 32) *fault = 1; break;
        case NOT: v = ~a; break;
        default: *fault = 1; return 0;
        }
        if (dst < 8) r[dst] = v;
    }
    return WREG_READ(out);
#undef WREG_READ
}
