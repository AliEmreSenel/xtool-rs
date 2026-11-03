// SPDX-License-Identifier: GPL-3.0-or-later
//
// A fixture for the Metal frontend: two compute kernels that wipe a canvas
// and scatter drifting sparks over rectangular regions of it. It covers
// structs of small packed integers, a constant buffer of structs, a uniform
// block by reference, texture writes, integer hashing, early returns and
// nested loops with narrow counters.

#include <metal_stdlib>
using namespace metal;

// An integer hash of three inputs, folded into [0, 1].
float hash01(uint a, uint b, uint c)
{
    int h = a * 73 + b * 151 + c * 313;
    h = (h << 11) ^ h;
    h = h * (h * h * 9277 + 104729) + 1299709;
    return float(h & 65535) / 65535.0f;
}

// One region of the canvas sparks are scattered over.
struct Region {
    ushort2 corner;
    ushort2 extent;
    uchar3 tint;
    uchar opacity;
    uchar fade;
    uchar radius;
};

// What every thread of one frame shares.
struct Frame {
    uint timeMs;
    uint regionCount;
    float sparksPerPixel;
    uchar passes;
    uchar slowdown;
};

kernel void wipe_canvas(texture2d<half, access::write> canvas [[ texture(0) ]],
                        uint2 gid [[ thread_position_in_grid ]]) {
    if (gid.x >= canvas.get_width() || gid.y >= canvas.get_height()) {
        return;
    }
    canvas.write(half4(0), gid);
}

kernel void scatter_sparks(constant Region *regions [[ buffer(0) ]],
                           constant Frame &frame [[ buffer(1) ]],
                           texture2d<half, access::write> canvas [[ texture(0) ]],
                           uint gid [[ thread_position_in_grid ]]) {
    int regionCount = int(frame.regionCount);

    // The thread's spark: find the region whose running total passes it.
    Region region;
    uint before = 0;
    int slot = -1;
    for (int i = 0; i < regionCount; i++) {
        region = regions[i];
        uint count = uint(frame.sparksPerPixel * float(region.extent.x) * float(region.extent.y));
        before += count;
        if (before > gid) {
            slot = before - gid;
            break;
        }
    }
    if (slot < 0) {
        return;
    }

    float speed = 0.05 / float(frame.slowdown);
    for (uchar pass = 0; pass < frame.passes; pass++) {
        uint seed = uint(slot) * uint(frame.passes) + uint(pass);
        uint life = uint(hash01(region.corner.x, region.corner.y, seed) * 1500) + 500;
        uint generation = frame.timeMs / life;
        uint age = frame.timeMs - generation * life;
        seed = seed * 5 + generation * 3;

        int x = region.corner.x + int(hash01(region.corner.x, region.corner.y, seed) * region.extent.x);
        int y = region.corner.y + int(hash01(region.corner.y, region.corner.x, seed + 1) * region.extent.y);
        x += int((hash01(seed, region.corner.x, 2) - 0.5) * speed * age);
        y += int((hash01(seed, region.corner.y, 3) - 0.5) * speed * age);
        if (x < region.corner.x
            || y < region.corner.y
            || x > region.corner.x + region.extent.x
            || y > region.corner.y + region.extent.y) {
            return;
        }

        half alpha = half(region.opacity) / 255;
        half fade = half(region.fade) / 255;
        for (uchar k = 0; k < pass; k++) {
            alpha -= fade;
        }
        half r = half(region.tint.r) / 255;
        half g = half(region.tint.g) / 255;
        half b = half(region.tint.b) / 255;
        half4 color = half4(r, g, b, alpha);

        uint radius = uint(region.radius);
        for (uint dx = 0; dx <= radius; dx++) {
            for (uint dy = 0; dy <= radius; dy++) {
                canvas.write(color, uint2(x + dx, y + dy));
            }
        }
    }
}
