// Copyright 2025 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Simple helpers for managing wgpu state and surfaces.
//!
//! This module is based on [`vello::util`](https://docs.rs/vello/latest/vello/util/index.html) module with modifications
//! for transparent surfaces.

use wgpu::util::{TextureBlitter, TextureBlitterBuilder};
use wgpu::{
    self, Adapter, BlendComponent, BlendFactor, BlendState, CompositeAlphaMode, Device, Features,
    Instance, MemoryBudgetThresholds, MemoryHints, PresentMode, Queue, Surface,
    SurfaceConfiguration, Texture, TextureFormat, TextureUsages, TextureView,
};
use winit::event_loop::OwnedDisplayHandle;

use crate::MasonryAppParams;
use crate::app_driver::WgpuLimits;
use crate::render_error::{Failure, RenderStage as Stage};

/// Simple wrapper with convenience methods for Instance.
#[derive(Debug)]
pub(crate) struct RenderContext {
    pub(crate) instance: Instance,
    options: DeviceOptions,
}

#[derive(Debug, Default)]
struct DeviceOptions {
    requested_features: Features,
    requested_limits: WgpuLimits,
    memory_hints: MemoryHints,
}

#[derive(Debug, Clone)]
pub(crate) struct DeviceHandle {
    pub(crate) adapter: Adapter,
    pub(crate) device: Device,
    pub(crate) queue: Queue,
}

/// Combination of surface and its configuration.
#[derive(Debug)]
pub(crate) struct RenderSurface {
    pub(crate) surface: Surface<'static>,
    pub(crate) config: SurfaceConfiguration,
    pub(crate) target_texture: Texture,
    pub(crate) target_view: TextureView,
    pub(crate) blitter: TextureBlitter,
    pub(crate) reconfigure: bool,
    pub(crate) retrying_timeout: bool,
    #[cfg(target_os = "macos")]
    pub(crate) resizing: bool,
}

impl RenderContext {
    /// Creates a render context for windows on the given `display`.
    pub(crate) fn new(display: OwnedDisplayHandle, params: &MasonryAppParams) -> Self {
        let backends = wgpu::Backends::from_env().unwrap_or_default();
        let flags = wgpu::InstanceFlags::from_build_config().with_env();
        let backend_options = wgpu::BackendOptions::from_env_or_default();
        let instance = Instance::new(wgpu::InstanceDescriptor {
            backends,
            flags,
            backend_options,
            memory_budget_thresholds: MemoryBudgetThresholds::default(),
            // Some backends require the display to be present, like GLES.
            display: Some(Box::new(display)),
        });
        Self {
            instance,
            options: params.into(),
        }
    }
}

impl From<&MasonryAppParams> for DeviceOptions {
    fn from(params: &MasonryAppParams) -> Self {
        Self {
            requested_features: params.requested_features,
            requested_limits: params.requested_limits.clone(),
            memory_hints: params.memory_hints.clone(),
        }
    }
}

impl DeviceOptions {
    fn descriptor(
        &self,
        supported_features: Features,
        adapter_limits: impl FnOnce() -> wgpu::Limits,
    ) -> wgpu::DeviceDescriptor<'static> {
        let required_limits = match &self.requested_limits {
            WgpuLimits::Default => wgpu::Limits::default(),
            WgpuLimits::Adapter => adapter_limits(),
            WgpuLimits::Custom(limits) => *limits.clone(),
        };
        wgpu::DeviceDescriptor {
            required_features: supported_features
                & (Features::CLEAR_TEXTURE | self.requested_features),
            required_limits,
            memory_hints: self.memory_hints.clone(),
            ..Default::default()
        }
    }
}

impl RenderContext {
    fn configure_surface(
        &self,
        device: &Device,
        surface: &Surface<'_>,
        config: &SurfaceConfiguration,
    ) -> Result<(), Failure> {
        validate_size(
            config.width,
            config.height,
            device.limits().max_texture_dimension_2d,
        )?;
        surface.configure(device, config);
        Ok(())
    }

    /// Creates a new surface for the specified window and dimensions.
    pub(crate) fn create_surface(
        &self,
        device_handle: &DeviceHandle,
        window: impl Into<wgpu::SurfaceTarget<'static>>,
        width: u32,
        height: u32,
        present_mode: PresentMode,
    ) -> Result<RenderSurface, Failure> {
        let surface = self
            .instance
            .create_surface(window.into())
            .map_err(|e| Stage::Surface.failed(e))?;
        let capabilities = surface.get_capabilities(&device_handle.adapter);
        let format = surface_format(&capabilities.formats)?;

        const PREMUL_BLEND_STATE: BlendState = BlendState {
            alpha: BlendComponent::REPLACE,
            color: BlendComponent {
                src_factor: BlendFactor::SrcAlpha,
                dst_factor: BlendFactor::Zero,
                operation: wgpu::BlendOperation::Add,
            },
        };
        // TODO: check if the window is transparent then set alpha_mode accordingly
        // also, Opaque mode may help in saving power.
        // blocked on winit not exposing a way to check for transparency
        let (alpha_mode, blitter) = if capabilities
            .alpha_modes
            .contains(&CompositeAlphaMode::PostMultiplied)
        {
            (
                CompositeAlphaMode::PostMultiplied,
                TextureBlitter::new(&device_handle.device, format),
            )
        } else if capabilities
            .alpha_modes
            .contains(&CompositeAlphaMode::PreMultiplied)
        {
            (
                CompositeAlphaMode::PreMultiplied,
                TextureBlitterBuilder::new(&device_handle.device, format)
                    .blend_state(PREMUL_BLEND_STATE)
                    .build(),
            )
        } else {
            // TODO: check if the only available mode is Inherit then log info that postmultipled blit is being used
            // TODO: check if non-opaque base color is used on unsupported device then warn
            let texture_blitter =
                if cfg!(windows) && device_handle.adapter.get_info().name.contains("AMD") {
                    tracing::info!(
                        "on Windows with AMD GPUs use premultiplied blitting even on opaque surface"
                    );
                    TextureBlitterBuilder::new(&device_handle.device, format)
                        .blend_state(PREMUL_BLEND_STATE)
                        .build()
                } else {
                    TextureBlitter::new(&device_handle.device, format)
                };
            (CompositeAlphaMode::Auto, texture_blitter)
        };

        let config = SurfaceConfiguration {
            usage: TextureUsages::RENDER_ATTACHMENT,
            format,
            width,
            height,
            present_mode,
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: vec![],
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        self.configure_surface(&device_handle.device, &surface, &config)?;
        let (target_texture, target_view) = create_targets(width, height, &device_handle.device);

        Ok(RenderSurface {
            surface,
            config,
            target_texture,
            target_view,
            blitter,
            reconfigure: false,
            retrying_timeout: false,
            #[cfg(target_os = "macos")]
            resizing: false,
        })
    }

    /// Resizes the surface to the new dimensions.
    pub(crate) fn resize_surface(
        &self,
        device_handle: &DeviceHandle,
        surface: &mut RenderSurface,
        width: u32,
        height: u32,
    ) -> Result<(), Failure> {
        surface.config.width = width;
        surface.config.height = height;
        self.configure_surface(&device_handle.device, &surface.surface, &surface.config)?;
        // TODO: Use clever resize semantics to avoid thrashing the memory allocator during a resize
        // especially important on metal.
        (surface.target_texture, surface.target_view) =
            create_targets(width, height, &device_handle.device);
        Ok(())
    }

    /// Handles changes of the window resizing state for a surface.
    ///
    /// On macOS/Metal, interactive window resizing is driven by `CoreAnimation` transactions. During
    /// that phase, enabling `present_with_transaction` avoids visible jitter.
    #[cfg(target_os = "macos")]
    pub(crate) fn on_window_resize_state_change(
        &self,
        device_handle: &DeviceHandle,
        surface: &mut RenderSurface,
        resizing: bool,
    ) -> Result<(), Failure> {
        if surface.resizing == resizing {
            return Ok(());
        }

        #[allow(
            unsafe_code,
            reason = "We only mutate a backend-specific flag on the Metal HAL surface when the runtime backend matches Metal"
        )]
        unsafe {
            if let Some(hal_surface) = surface.surface.as_hal::<::wgpu::hal::api::Metal>() {
                let guard = hal_surface.render_layer().lock();
                guard.setPresentsWithTransaction(resizing);
            }
        }

        // The flag affects presentation behavior and must be applied via reconfigure.
        self.configure_surface(&device_handle.device, &surface.surface, &surface.config)?;
        surface.resizing = resizing;
        Ok(())
    }

    pub(crate) fn set_present_mode(
        &self,
        device_handle: &DeviceHandle,
        surface: &mut RenderSurface,
        present_mode: PresentMode,
    ) -> Result<(), Failure> {
        surface.config.present_mode = present_mode;
        self.configure_surface(&device_handle.device, &surface.surface, &surface.config)
    }

    /// Creates a compatible device handle.
    pub(crate) async fn create_device(
        &self,
        window: impl Into<wgpu::SurfaceTarget<'static>>,
    ) -> Result<DeviceHandle, Failure> {
        let surface = self
            .instance
            .create_surface(window.into())
            .map_err(|e| Stage::Surface.failed(e))?;
        let compatible_surface = Some(&surface);

        let adapter =
            wgpu::util::initialize_adapter_from_env_or_default(&self.instance, compatible_surface)
                .await
                .map_err(|e| Stage::Adapter.failed(e))?;
        let descriptor = self
            .options
            .descriptor(adapter.features(), || adapter.limits());
        let (device, queue) = adapter
            .request_device(&descriptor)
            .await
            .map_err(|e| Stage::Device.failed(e))?;

        Ok(DeviceHandle {
            adapter,
            device,
            queue,
        })
    }
}

/// Masonry renders into an intermediate texture because surface textures are not suitable for all
/// backend paths directly.
///
/// The Vello path needs storage binding for compute-based rendering, while the Vello Hybrid path
/// renders through a color attachment. We therefore provision one intermediate texture that
/// supports both backends and then blit to the surface.
fn create_targets(width: u32, height: u32, device: &Device) -> (Texture, TextureView) {
    let target_texture = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        usage: TextureUsages::STORAGE_BINDING
            | TextureUsages::TEXTURE_BINDING
            | TextureUsages::COPY_DST
            | TextureUsages::RENDER_ATTACHMENT,
        format: TextureFormat::Rgba8Unorm,
        view_formats: &[],
    });
    let target_view = target_texture.create_view(&wgpu::TextureViewDescriptor::default());
    (target_texture, target_view)
}

fn validate_size(width: u32, height: u32, limit: u32) -> Result<(), Failure> {
    if width == 0 || height == 0 || width > limit || height > limit {
        return Err(Stage::Configure.failed(format!(
            "invalid surface size {width}x{height} (limit {limit})"
        )));
    }
    Ok(())
}

fn surface_format(formats: &[TextureFormat]) -> Result<TextureFormat, Failure> {
    formats
        .iter()
        .copied()
        .find(|it| matches!(it, TextureFormat::Rgba8Unorm | TextureFormat::Bgra8Unorm))
        .ok_or_else(|| Stage::Format.failed(format!("unsupported surface formats {formats:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_surface_setup_reports_the_stage() {
        assert_eq!(surface_format(&[]).unwrap_err().stage, Stage::Format);
        assert_eq!(
            surface_format(&[TextureFormat::R32Float])
                .unwrap_err()
                .stage,
            Stage::Format
        );
        assert_eq!(
            surface_format(&[TextureFormat::R32Float, TextureFormat::Bgra8Unorm]).unwrap(),
            TextureFormat::Bgra8Unorm
        );
        for (w, h) in [(0, 2), (2, 0), (9, 8), (8, 9)] {
            assert_eq!(validate_size(w, h, 8).unwrap_err().stage, Stage::Configure);
        }
        validate_size(8, 8, 8).unwrap();
    }

    #[test]
    fn requested_features_are_intersected_with_adapter_features() {
        let options = DeviceOptions {
            requested_features: Features::TIMESTAMP_QUERY,
            ..DeviceOptions::default()
        };
        let request = options.descriptor(Features::CLEAR_TEXTURE, wgpu::Limits::default);
        assert_eq!(request.required_features, Features::CLEAR_TEXTURE);
    }

    #[test]
    fn memory_hints_are_independent_of_features_and_limits() {
        let options = DeviceOptions::default();
        let request = options.descriptor(Features::empty(), wgpu::Limits::default);
        assert!(matches!(request.memory_hints, MemoryHints::Performance));

        let options = DeviceOptions::from(
            &MasonryAppParams::default()
                .with_memory_hints(MemoryHints::MemoryUsage)
                .with_wgpu_features(Features::TIMESTAMP_QUERY)
                .with_wgpu_limits(WgpuLimits::Adapter),
        );
        let request = options.descriptor(Features::TIMESTAMP_QUERY, || wgpu::Limits {
            max_bind_groups: 7,
            ..wgpu::Limits::default()
        });
        assert!(matches!(request.memory_hints, MemoryHints::MemoryUsage));
        assert_eq!(request.required_limits.max_bind_groups, 7);
        assert_eq!(request.required_features, Features::TIMESTAMP_QUERY);
    }
}
