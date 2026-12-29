@group(0) @binding(0) var<storage, read> code: array<vec4<u32>>;
@group(0) @binding(1) var<storage, read_write> fragments: array<vec4<u32>>;

// Little-endian x86 bytes. The linker patches zeroed disp32 fields after
// compaction. Bytes 12..14 are always zero before relocation, byte 15 is n.
fn make(n: u32, x: u32, y: u32, z: u32) -> vec4<u32> {
    return vec4<u32>(x, y, z, n << 24u);
}

// pop rcx; pop rax; optional REX.W; body (including push rax)
fn alu(wide: bool, body: u32, n: u32) -> vec4<u32> {
    if wide {
        return make(n + 3u, 0x485859u | (body << 24u), body >> 8u, 0u);
    }
    return make(n + 2u, 0x5859u | (body << 16u), body >> 16u, 0u);
}

// Clear edx before cmp so setcc dl produces a full-width Boolean.
fn compare(wide: bool, cc: u32) -> vec4<u32> {
    if wide {
        return make(11u, 0xd2315859u, 0x0fc83948u, 0x52c200u | cc);
    }
    return make(10u, 0xd2315859u, 0x0fc839u | (cc << 24u), 0x52c2u);
}

fn encode(inst: vec4<u32>) -> vec4<u32> {
    let a = inst.y;
    let b = inst.z;
    let wide = a == 64u;
    let frame = a << 3u;
    switch inst.x {
        case 1u: { return make(11u, 0xb848u | (a << 16u), (a >> 16u) | (b << 16u), 0x500000u | (b >> 16u)); } // Imm
        case 2u: { return make(6u, 0xb5ffu | (a << 16u), a >> 16u, 0u); } // Load
        case 3u: { return make(6u, 0x858fu | (a << 16u), a >> 16u, 0u); } // Store
        case 4u: { return make(11u, 0xe5894855u, 0xec8148u | (frame << 24u), frame >> 8u); } // Enter
        case 5u: { return make(5u, 0xc2c958u | (frame << 24u), (frame >> 8u) & 255u, 0u); } // Ret
        case 6u: { return make(6u, 0xe8u, 0x5000u, 0u); } // Call
        case 7u: { return make(5u, 0xe9u, 0u, 0u); } // Jump
        case 8u: { return make(10u, 0xc0854858u, 0x840fu, 0u); } // Jz
        case 9u: { return alu(wide, 0x50c801u, 3u); } // Add
        case 10u: { return alu(wide, 0x50c829u, 3u); } // Sub
        case 11u: { return alu(wide, 0x50c1af0fu, 4u); } // Mul
        case 12u, 13u: { // Div, Rem: checked divmod helper, push rax or rdx
            let last = select(0x52000000u, 0x50000000u, inst.x == 12u);
            if a == 32u { return make(12u, 0xc9895859u, 0xe8c089u, last); }
            return make(8u, 0xe85859u, last, 0u);
        }
        case 14u: { return alu(wide, 0x50c821u, 3u); } // And
        case 15u: { return alu(wide, 0x50c809u, 3u); } // Or
        case 16u: { return alu(wide, 0x50c831u, 3u); } // Xor
        case 17u: { return alu(wide, 0x50e0d3u, 3u); } // Shl
        case 18u: { return alu(wide, 0x50e8d3u, 3u); } // Shr
        case 19u: { return alu(wide, 0x50c0d3u, 3u); } // Rol
        case 20u: { return alu(wide, 0x50c8d3u, 3u); } // Ror
        case 21u: { // Not
            if wide { return make(5u, 0xd0f74858u, 0x50u, 0u); }
            return make(4u, 0x50d0f758u, 0u, 0u);
        }
        case 22u: { return compare(wide, 0x94u); } // Eq
        case 23u: { return compare(wide, 0x95u); } // Ne
        case 24u: { return compare(wide, 0x92u); } // Lt
        case 25u: { return compare(wide, 0x96u); } // Le
        case 26u: { return compare(wide, 0x97u); } // Gt
        case 27u: { return compare(wide, 0x93u); } // Ge
        case 28u: { return make(4u, 0x50c08958u, 0u, 0u); } // Narrow
        case 29u: { return make(15u, 0xbeu, 0xba00u | (b << 16u), 0xe80000u | (b >> 16u)); } // Text
        case 30u: { return make(6u, 0xe858u, 0u, 0u); } // Print
        case 31u: { return make(15u, 0xb9u | (a << 8u), 0x0c394800u | (a >> 24u), 0x830f24u); } // Bounds
        case 32u: { return make(9u, 0x8d048b59u, 0u, 0x50u); } // Index
        default: { return vec4<u32>(0u); } // linker rejects length zero
    }
}

@compute @workgroup_size(64)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= arrayLength(&code) || gid.x >= arrayLength(&fragments) { return; }
    fragments[gid.x] = encode(code[gid.x]);
}
