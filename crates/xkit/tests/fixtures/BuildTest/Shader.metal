//
//  Shader.metal
//  BuildTest
//
//  The Metal kernel the build compiles to an AIR module and links into
//  the app bundle's default.metallib.
//

kernel void fillKernel(device float4 *out [[buffer(0)]],
                       uint2 gid [[thread_position_in_grid]]) {
    out[gid.x] = float4(1.0, 0.5, 0.25, 1.0);
}
