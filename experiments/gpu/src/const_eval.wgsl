// Constant table materialization: a single fixed, bounded data-parallel VM.
// The host either validates every byte (including Rust's checked arithmetic)
// or discards the whole result. Never generate a shader from Rust source.
@group(0) @binding(0) var<storage, read> tape: array<u32>;
@group(0) @binding(1) var<storage, read_write> table: array<u32>;

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= arrayLength(&table)) { return; }
    let count = min(tape[0], 128u);
    var r: array<u32, 8>;
    r[0] = id.x;
    if (tape[3] == 0u) { r[0] = tape[4u + 4u * count + id.x]; }
    for (var pc = 0u; pc < count; pc++) {
        let base = 4u + 4u * pc;
        let tag = tape[base];
        let dst = tape[base + 1u] & 7u;
        let x = tape[base + 2u];
        let y = tape[base + 3u];
        let a = select(r[x & 7u], x, (tag & 256u) != 0u);
        let b = select(r[y & 7u], y, (tag & 512u) != 0u);
        var v: u32;
        switch (tag & 255u) {
            case 9u:  { v = a + b; }
            case 10u: { v = a - b; }
            case 11u: { v = a * b; }
            case 14u: { v = a & b; }
            case 15u: { v = a | b; }
            case 16u: { v = a ^ b; }
            case 17u: { v = a << (b & 31u); }
            case 18u: { v = a >> (b & 31u); }
            case 19u: { v = (a << (b & 31u)) | (a >> ((32u - b) & 31u)); }
            case 20u: { v = (a >> (b & 31u)) | (a << ((32u - b) & 31u)); }
            case 21u: { v = ~a; }
            default: { return; }
        }
        r[dst] = v;
    }
    table[id.x] = select(r[tape[1] & 7u], tape[1], tape[2] != 0u);
}
