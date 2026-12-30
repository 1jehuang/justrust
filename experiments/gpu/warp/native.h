// SysV x86-64: uint f(uint). 13 + 6 * MAX_OPS + 5 <= 1170 bytes.
enum { X64_ENTER = 13, X64_RET = 5 };
static inline uint x64_size(uint op) {
    return op == IMM || op == MUL ? 6u : op == LOAD || op == STORE || op == NOT ? 4u : 5u;
}

// RDX = entry RSP. Slot j is [rdx-128+4*j], encoded with signed disp8.
static inline void x64_frame(global uchar *out, uint bytes) {
    uint n = 0;
    out[n++] = 0x48; out[n++] = 0x89; out[n++] = 0xe2;  // mov rdx,rsp
    out[n++] = 0x48; out[n++] = 0x81; out[n++] = 0xec;  // sub rsp,128
    out[n++] = 0x80; out[n++] = 0; out[n++] = 0; out[n++] = 0;
    out[n++] = 0x89; out[n++] = 0x7a; out[n++] = 0x80;  // [rdx-128] = edi
    n = bytes - X64_RET;
    out[n++] = 0x58;
    out[n++] = 0x48; out[n++] = 0x89; out[n++] = 0xd4;  // mov rsp,rdx
    out[n++] = 0xc3;
}

// Only after lower() has validated the entire stack and frame. Each lane
// owns disjoint byte ranges, even when instructions straddle word boundaries.
static inline void emit_x64(local const uint *ir, uint count, global uchar *out) {
    for (uint i = get_local_id(0); i < count; i += get_local_size(0)) {
        uint w = ir[2*i], op = w & 255u, n = w >> 8, arg = ir[2*i+1];
        if (op == IMM) {
            out[n++] = 0xb8;  // mov eax,imm32
            for (uint b = 0; b < 32; b += 8) out[n++] = (uchar)(arg >> b);
        } else if (op == LOAD) {
            out[n++] = 0x8b; out[n++] = 0x42; out[n++] = (uchar)(128 + 4*arg);
        } else if (op == STORE) {
            out[n++] = 0x58;  // pop rax
            out[n++] = 0x89; out[n++] = 0x42; out[n++] = (uchar)(128 + 4*arg);
            continue;
        } else if (op == NOT) {
            out[n++] = 0x58; out[n++] = 0xf7; out[n++] = 0xd0;
        } else {
            out[n++] = 0x59; out[n++] = 0x58;  // pop rcx (rhs), pop rax (lhs)
            switch (op) {
            case ADD: out[n++] = 0x01; out[n++] = 0xc8; break;
            case SUB: out[n++] = 0x29; out[n++] = 0xc8; break;
            case MUL: out[n++] = 0x0f; out[n++] = 0xaf; out[n++] = 0xc1; break;
            case AND: out[n++] = 0x21; out[n++] = 0xc8; break;
            case OR:  out[n++] = 0x09; out[n++] = 0xc8; break;
            case XOR: out[n++] = 0x31; out[n++] = 0xc8; break;
            case SHL: out[n++] = 0xd3; out[n++] = 0xe0; break;
            case SHR: out[n++] = 0xd3; out[n++] = 0xe8; break;
            }
        }
        out[n++] = 0x50;  // push rax, zero-extended u32
    }
}

// Each actor owns a disjoint, zeroed 2048-byte prefix. All offsets and
// sizes fit in 32 bits. Upper halves and all reserved fields stay zero.
static inline void section(global uint *obj, uint id, uint name, uint type,
                           uint flags, uint offset, uint size, uint align) {
    global uint *h = obj + 16*(id+1);
    h[0] = name; h[1] = type; h[2] = flags;
    h[6] = offset; h[8] = size; h[12] = align;
}

static inline void object(global uint *obj, global const uchar *src, uint span,
                          uint code_bytes, uint n) {
    // ET_REL, EM_X86_64. Use the same string table for symbols and sections.
    obj[0] = 0x464c457f; obj[1] = 0x010102;
    obj[4] = (62u << 16) | 1u; obj[5] = 1;
    obj[10] = 64; obj[13] = 64; obj[14] = 64u << 16; obj[15] = (4u << 16) | 6u;
    constant const char *labels = "\0.text\0.rodata\0.symtab\0.strtab\0.note.GNU-stack";
    global uchar *strings = (global uchar *)obj + 448;
    for (uint j = 0; j < 47; ++j) strings[j] = labels[j];
    uint len = span & 15, second = 48 + len;
    for (uint j = 0; j < len; ++j) strings[47+j] = strings[second+j] = src[(span >> 4)+j];
    for (uint j = 0; j < 6; ++j) strings[second+len+j] = "_table"[j];

    section(obj, 1,  1, 1, 6,  768, code_bytes, 16);
    section(obj, 2,  7, 1, 2, 2048, 4*n, 4);
    section(obj, 3, 15, 2, 0,  576, 72, 8);
    section(obj, 4, 23, 3, 0,  448, second+len+7, 1);
    section(obj, 5, 31, 1, 0,  768, 0, 1);  // no executable stack
    global uint *sh = obj + 64;
    sh[10] = 4; sh[11] = 1; sh[14] = 24;     // link, first global, entry size
    global uint *sym = obj + 576/4;
    sym[6] = 47; sym[7] = 0x10012; sym[10] = code_bytes;
    sym[12] = second; sym[13] = 0x20011; sym[16] = 4*n;
}
