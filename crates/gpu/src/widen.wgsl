// SPDX-License-Identifier: GPL-3.0-or-later

// The GPU twin of `pack::unpack_samples` and `pack::pack_samples_into`: `widen`
// turns packed `u16` pairs into one `u32` a sample, `narrow` packs one `u32` a
// sample (low 16 bits) back into pairs, the high half of an odd tail 0. One
// invocation a packed word, so no word is written twice. The words are laid
// out `row` to a row so a large count stays inside the per-axis workgroup
// limit.

struct Params {
    word_count: u32,
    sample_count: u32,
    row: u32,
    pad: u32,
}

@group(0) @binding(0) var<storage, read> input: array<u32>;
@group(0) @binding(1) var<storage, read_write> output: array<u32>;
@group(0) @binding(2) var<uniform> params: Params;

@compute @workgroup_size(8, 8)
fn widen(@builtin(global_invocation_id) global_id: vec3<u32>) {
    if (global_id.x >= params.row) {
        return;
    }
    let word = global_id.y * params.row + global_id.x;
    if (word >= params.word_count) {
        return;
    }
    let packed = input[word];
    let first = word * 2u;
    output[first] = packed & 0xffffu;
    if (first + 1u < params.sample_count) {
        output[first + 1u] = packed >> 16u;
    }
}

@compute @workgroup_size(8, 8)
fn narrow(@builtin(global_invocation_id) global_id: vec3<u32>) {
    if (global_id.x >= params.row) {
        return;
    }
    let word = global_id.y * params.row + global_id.x;
    if (word >= params.word_count) {
        return;
    }
    let first = word * 2u;
    var packed = input[first] & 0xffffu;
    if (first + 1u < params.sample_count) {
        packed = packed | ((input[first + 1u] & 0xffffu) << 16u);
    }
    output[word] = packed;
}
