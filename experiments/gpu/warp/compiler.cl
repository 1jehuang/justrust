// One bounded launch, no host decisions between stages. For a wide table
// each tile reparses the immutable source rather than waiting on another
// workgroup. Only tile 0 writes the object's prefix. No grid-wide spinlock.
#define MAX_OPS 192u
enum { IMM=1, LOAD, STORE, ADD, SUB, MUL, AND, OR, XOR, SHL, SHR, NOT };
#include "front.h"
#include "regs.h"
#include "native.h"
#include "slice.h"

typedef struct { uint len, fuel, quantum; uchar text[1024]; } Request;

kernel void compile_batch(global const Request *batch, uint width, uint tile_size,
                          global uint *output) {
    const uint group = get_group_id(0), lane = get_local_id(0), lanes = get_local_size(0);
    const uint tiles = (width + tile_size - 1) / tile_size;
    const uint job = group / tiles, first = group % tiles * tile_size;
    const uint size = min(tile_size, width - first);
    global const Request *req = batch + job;
    global uint *obj = output + 4*get_num_groups(0) + job*(512+width);
    local uint ir[2*MAX_OPS], tape[256+32+16+2*(MAX_OPS+1)];
    local uint status, overflow;

    if (!first) for (uint j = lane; j < 512; j += lanes) obj[j] = 0;
    barrier(CLK_GLOBAL_MEM_FENCE);
    if (lane == 0) {
        uint name = 0, count = compile_fn(req->text, req->len, ir, &name);
        status = !count ? 1u : !lower(ir, count, tape) ? 2u : 0u;
        overflow = 0;
        if (!status && !first) {
            uint bytes = emit_x64(ir, count, (global uchar *)obj + 768);
            if (bytes) object(obj, req->text, name, bytes, width);
            else status = 3;
        }
    }
    barrier(CLK_LOCAL_MEM_FENCE);

    // Every lane advances the same small scheduler state. CHARGE: one
    // credit per table entry. A depleted or incomplete tile is not an object.
    uint fuel = req->fuel > first ? min(size, req->fuel - first) : 0;
    uint remaining = size, turns = 0, fault = 0;
    if (!status) {
        while (remaining && fuel && turns < size) {
            uint take = grant(grant(remaining, fuel), req->quantum);
            if (!take || take > remaining || take > fuel || take > req->quantum) break;
            uint2 next = debit(remaining, fuel, take);
            if (next.x != remaining - take || next.y != fuel - take) break;
            uint start = first + size - remaining;
            for (uint j = lane; j < take; j += lanes) {
                obj[512 + start + j] = evaluate(tape, start + j, &fault);
            }
            remaining = next.x;
            fuel = next.y;
            ++turns;
        }
    }
    if (fault) atomic_or(&overflow, 1u);
    barrier(CLK_LOCAL_MEM_FENCE);
    if (lane == 0) {
        uint error = status ? status : overflow ? 4u : remaining ? 5u : 0u;
        vstore4((uint4)(error, size - remaining, fuel, turns), group, output);
    }
}
