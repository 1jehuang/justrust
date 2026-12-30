// One ASCII Rust const fn. Identifier spans pack (byte offset << 4) | length,
// never a hash. One lane owns the parse. No recursive calls or heap allocation.
enum {
    wfr_id = 256, wfr_num, wfr_shl, wfr_shr, wfr_arrow, wfr_eof, wfr_bad,
    wfr_stmt, wfr_operand, wfr_infix
};
typedef struct { uint pos, arg; } wfr_cursor;

static inline uint wfr_alpha(uint c) {
    return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || c == '_';
}

static inline uint wfr_next(global const uchar *src, uint len, wfr_cursor *cur) {
    uint i = cur->pos;
    for (; i < len; ++i) {
        uint c = src[i];
        if (c != ' ' && (c < 9u || c > 13u)) break;
    }
    if (i == len) return wfr_eof;
    uint start = i, tok = src[i++];
    if (wfr_alpha(tok)) {
        for (; i < len; ++i) {
            uint c = src[i];
            if (!wfr_alpha(c) && (c < '0' || c > '9')) break;
            if (i - start >= 15u) return wfr_bad;
        }
        cur->arg = (start << 4) | (i - start);
        tok = wfr_id;
    } else if (tok >= '0' && tok <= '9') {
        uint v = tok - '0';
        for (; i < len && src[i] >= '0' && src[i] <= '9'; ++i) {
            uint d = src[i] - '0';
            if (v > 429496729u || (v == 429496729u && d > 5u)) return wfr_bad;
            v = 10u * v + d;
        }
        cur->arg = v;
        tok = wfr_num;
    } else if (i < len) {
        uint c = src[i];
        if (tok == '-' && c == '>') tok = wfr_arrow;
        else if (tok == '<' && c == '<') tok = wfr_shl;
        else if (tok == '>' && c == '>') tok = wfr_shr;
        if (tok >= 256u) ++i;
    }
    cur->pos = i;
    return tok;
}

// The supplied string contains adjacent words of the same width.
static inline uint wfr_member(global const uchar *src, uint span,
                              constant const char *words, uint size) {
    uint n = span & 15u;
    for (uint i = 0u; n && i + n <= size; i += n) {
        uint j = 0u;
        for (; j < n && src[(span >> 4) + j] == (uchar)words[i + j]; ++j) {}
        if (j == n) return 1u;
    }
    return 0u;
}

// Strict and reserved Rust keywords through edition 2024. Only declarations
// need this check: all expression names must resolve to a declaration.
static inline uint wfr_name_ok(global const uchar *src, uint span) {
#define WFR_IN(words) wfr_member(src, span, words, sizeof(words) - 1u)
    switch (span & 15u) {
    case 1: return src[span >> 4] != '_';
    case 2: return !WFR_IN("as" "do" "fn" "if" "in");
    case 3: return !WFR_IN("box" "dyn" "for" "gen" "let" "mod" "mut" "pub" "ref" "try" "use");
    case 4: return !WFR_IN("Self" "else" "enum" "impl" "loop" "move" "priv" "self" "true" "type");
    case 5: return !WFR_IN("async" "await" "break" "const" "crate" "false" "final"
                           "macro" "match" "super" "trait" "where" "while" "yield");
    case 6: return !WFR_IN("become" "extern" "return" "static" "struct" "typeof" "unsafe");
    case 7: return !WFR_IN("unsized" "virtual");
    case 8: return !WFR_IN("abstract" "continue" "override");
    default: return 1u;
    }
#undef WFR_IN
}

static inline uint wfr_same(global const uchar *src, uint a, uint b) {
    uint n = a & 15u;
    if (n != (b & 15u)) return 0u;
    for (uint i = 0u; i < n; ++i)
        if (src[(a >> 4) + i] != src[(b >> 4) + i]) return 0u;
    return 1u;
}

// Pending operator: high nibble is Rust precedence, low nibble is IR opcode.
static inline uint wfr_binary(uint tok) {
    switch (tok) {
    case '|':     return (1u << 4) | OR;
    case '^':     return (2u << 4) | XOR;
    case '&':     return (3u << 4) | AND;
    case wfr_shl: return (4u << 4) | SHL;
    case wfr_shr: return (4u << 4) | SHR;
    case '+':     return (5u << 4) | ADD;
    case '-':     return (5u << 4) | SUB;
    case '*':     return (6u << 4) | MUL;
    default:      return 0u;
    }
}

// Only the first 2 * count words are output. The unused tail serves as a
// backward-growing shunting-yard stack of (operator, depth). Each pending
// operator will emit one instruction, so count <= top <= MAX_OPS.
static inline uint compile_fn(global const uchar *src, uint len, local uint *ir, uint *name) {
    if (len == 0u || len > 1024u) return 0u;
    wfr_cursor cur = {0u, 0u};
    ushort names[32];
#define WFR_NEXT() wfr_next(src, len, &cur)
#define WFR_IS(s) ((cur.arg & 15u) == sizeof(s) - 1u && wfr_member(src, cur.arg, s, sizeof(s) - 1u))
    if (WFR_NEXT() != wfr_id || !WFR_IS("const") ||
        WFR_NEXT() != wfr_id || !WFR_IS("fn") ||
        WFR_NEXT() != wfr_id || !wfr_name_ok(src, cur.arg) || WFR_IS("main")) return 0u;
    *name = cur.arg;
    if (WFR_NEXT() != '(' || WFR_NEXT() != wfr_id || !wfr_name_ok(src, cur.arg)) return 0u;
    names[0] = (ushort)cur.arg;
    if (WFR_NEXT() != ':' || WFR_NEXT() != wfr_id || !WFR_IS("u32") ||
        WFR_NEXT() != ')' || WFR_NEXT() != wfr_arrow ||
        WFR_NEXT() != wfr_id || !WFR_IS("u32") || WFR_NEXT() != '{') return 0u;

    uint slots = 1u, binding = 0u, count = 0u, top = MAX_OPS;
    uint depth = 0u, live = 0u, state = wfr_stmt;
    for (uint step = 0u; step < len; ++step) {
        uint tok = WFR_NEXT(), op;
        if (state == wfr_stmt) {
            state = wfr_operand;
            if (tok == wfr_id && WFR_IS("let")) {
                if (slots >= 32u || WFR_NEXT() != wfr_id || !wfr_name_ok(src, cur.arg)) return 0u;
                binding = cur.arg;
                if (WFR_NEXT() != '=') return 0u;
                continue;
            }
        }
        if (state == wfr_operand) {
            if (tok == '(') {
                ++depth;
                continue;
            }
            if (tok == wfr_num || tok == wfr_id) {
                if (count >= top || live >= 16u) return 0u;
                uint arg = cur.arg;
                if (tok == wfr_id) {
                    uint i = slots;
                    for (; i > 0u && !wfr_same(src, names[i - 1u], arg); --i) {}
                    if (!i) return 0u;
                    arg = i - 1u;
                }
                ir[2u * count] = tok == wfr_num ? IMM : LOAD;
                ir[2u * count + 1u] = arg;
                ++count;
                ++live;
                state = wfr_infix;
                continue;
            }
            if (tok != '!') return 0u;
            op = (7u << 4) | NOT;
        } else {
            op = wfr_binary(tok);
            if (!op) {
                if (tok == ')') {
                    if (!depth) return 0u;
                } else if (depth || tok != (binding ? ';' : '}')) return 0u;
            }
            // Binary operators associate left. A delimiter drains this depth.
            for (; top < MAX_OPS; ++top) {
                uint prev = ir[2u * top];
                if (ir[2u * top + 1u] != depth || (prev >> 4) < (op >> 4)) break;
                uint code = prev & 15u;
                if (code != NOT) {
                    if (live < 2u) return 0u;
                    --live;
                }
                // count == top is safe: the pending pair was just read.
                ir[2u * count] = code;
                ir[2u * count + 1u] = 0u;
                ++count;
            }
            if (tok == ')') {
                --depth;
                continue;
            }
            if (!op) {
                if (top != MAX_OPS || live != 1u) return 0u;
                if (!binding) return WFR_NEXT() == wfr_eof ? count : 0u;
                if (count >= MAX_OPS || slots >= 32u) return 0u;
                // Publish the binding only after its RHS (shadowing).
                ir[2u * count] = STORE;
                ir[2u * count + 1u] = slots;
                ++count;
                names[slots++] = (ushort)binding;
                binding = live = 0u;
                state = wfr_stmt;
                continue;
            }
        }
        if (count >= top) return 0u;
        --top;
        ir[2u * top] = op;
        ir[2u * top + 1u] = depth;
        state = wfr_operand;
    }
    return 0u;
#undef WFR_IS
#undef WFR_NEXT
}
