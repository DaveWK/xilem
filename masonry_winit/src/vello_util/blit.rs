// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Copies a frame to its surface, converting between alpha encodings.
//!
//! This needs a shader, because a fixed-function blend cannot undo
//! premultiplication for a compositor that expects straight alpha.

use wgpu::{CompositeAlphaMode, Device, TextureFormat, TextureView};

#[derive(Debug)]
pub(crate) struct Blitter(wgpu::RenderPipeline);

impl Blitter {
    pub(super) fn new(
        device: &Device,
        format: TextureFormat,
        input_premultiplied: bool,
        transparent: bool,
        mode: CompositeAlphaMode,
    ) -> Self {
        // Inherit uses native compositing (normally premultiplied). Always
        // flatten opaque windows over black, even on alpha-only surfaces.
        // Premultiplied fallback also preserves the Windows AMD workaround.
        let opaque =
            !transparent || matches!(mode, CompositeAlphaMode::Opaque | CompositeAlphaMode::Auto);
        let output_premultiplied = opaque || mode != CompositeAlphaMode::PostMultiplied;
        let shader = device.create_shader_module(wgpu::include_wgsl!("blit.wgsl"));
        Self(
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Masonry surface blit"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: None,
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: None,
                    compilation_options: wgpu::PipelineCompilationOptions {
                        constants: &[
                            ("input_premultiplied", f64::from(input_premultiplied)),
                            ("output_premultiplied", f64::from(output_premultiplied)),
                            ("opaque", f64::from(opaque)),
                        ],
                        ..wgpu::PipelineCompilationOptions::default()
                    },
                    targets: &[Some(format.into())],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            }),
        )
    }

    // The intermediate view only changes on surface creation or resize.
    pub(crate) fn bind(&self, device: &Device, source: &TextureView) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Masonry blit source"),
            layout: &self.0.get_bind_group_layout(0),
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(source),
            }],
        })
    }

    pub(crate) fn copy(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        binding: &wgpu::BindGroup,
        target: &TextureView,
    ) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Masonry surface blit"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations::default(),
            })],
            ..wgpu::RenderPassDescriptor::default()
        });
        pass.set_pipeline(&self.0);
        pass.set_bind_group(0, binding, &[]);
        pass.draw(0..3, 0..1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wgpu::CompositeAlphaMode::{Inherit, Opaque, PostMultiplied, PreMultiplied};

    #[test]
    #[ignore = "requires a WGPU adapter, including software Vulkan"]
    fn offscreen_alpha_conversion() {
        let instance = wgpu::Instance::default();
        let adapter =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
                .unwrap();
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).unwrap();
        let size = wgpu::Extent3d {
            width: 2,
            height: 1,
            depth_or_array_layers: 1,
        };
        let format = TextureFormat::Rgba8Unorm;
        let texture = |usage| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
        };
        use wgpu::TextureUsages as Usage;
        let src = texture(Usage::TEXTURE_BINDING | Usage::COPY_DST);
        let dst = texture(Usage::RENDER_ATTACHMENT | Usage::COPY_SRC);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 8,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        // The second pixel is transparent black, including for division by alpha.
        // Avoid half-way rounding when dividing by alpha. For example,
        // 64 / 128 maps to 127.5 in UNORM8 and can round either way.
        let straight = [255, 64, 0, 128];
        let premul = [128, 32, 0, 128];
        let flat = [128, 32, 0, 255];
        for (input, mode, transparent, expected) in [
            (straight, PostMultiplied, true, straight),
            (straight, PreMultiplied, true, premul),
            (straight, Inherit, true, premul),
            (premul, PreMultiplied, true, premul),
            (premul, PostMultiplied, true, straight),
            (straight, PreMultiplied, false, flat),
            (premul, PostMultiplied, false, flat),
            (straight, Opaque, false, flat),
            (premul, Opaque, true, flat),
        ] {
            let mut pixels = [0; 8];
            pixels[..4].copy_from_slice(&input);
            queue.write_texture(
                src.as_image_copy(),
                &pixels,
                wgpu::TexelCopyBufferLayout::default(),
                size,
            );
            let blitter = Blitter::new(&device, format, input == premul, transparent, mode);
            let mut encoder =
                device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            let binding = blitter.bind(
                &device,
                &src.create_view(&wgpu::TextureViewDescriptor::default()),
            );
            blitter.copy(
                &mut encoder,
                &binding,
                &dst.create_view(&wgpu::TextureViewDescriptor::default()),
            );
            encoder.copy_texture_to_buffer(
                dst.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout::default(),
                },
                size,
            );
            queue.submit([encoder.finish()]);
            readback
                .slice(..)
                .map_async(wgpu::MapMode::Read, |result| result.unwrap());
            device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            let mapped = readback.slice(..).get_mapped_range().unwrap();
            assert_eq!(&mapped[..4], &expected, "{input:?} to {mode:?}");
            assert_eq!(
                &mapped[4..],
                &[0, 0, 0, if expected == flat { 255 } else { 0 }]
            );
            drop(mapped);
            readback.unmap();
        }
    }
}
