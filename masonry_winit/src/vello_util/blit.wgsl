// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

// One fullscreen triangle. Both textures have the same physical size.
@vertex
fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    let corners = array(vec2f(-1, -1), vec2f(3, -1), vec2f(-1, 3));
    return vec4f(corners[index], 0, 1);
}

@group(0) @binding(0) var source: texture_2d<f32>;
override input_premultiplied: bool;
override output_premultiplied: bool;
override opaque: bool;

@fragment
fn fragment(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = textureLoad(source, vec2i(position.xy), 0);
    var rgb = pixel.rgb;
    if !input_premultiplied && output_premultiplied {
        rgb *= pixel.a;
    } else if input_premultiplied && !output_premultiplied {
        rgb = vec3f(0);
        if pixel.a > 0.0 {
            rgb = pixel.rgb / pixel.a;
        }
    }
    return vec4f(rgb, select(pixel.a, 1.0, opaque));
}
