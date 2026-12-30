// Copyright 2025 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Simple helpers for managing wgpu state and surfaces.
//!
//! This module is based on [`vello::util`](https://docs.rs/vello/latest/vello/util/index.html) module with modifications
//! for transparent surfaces.

mod blit;

use masonry_core::peniko::ImageAlphaType;
use wgpu::{
    self, Adapter, CompositeAlphaMode, Device, Features, Instance, MemoryBudgetThresholds,
    MemoryHints, PresentMode, Queue, Surface, SurfaceConfiguration, TextureFormat, TextureUsages,
    TextureView,
};
use winit::event_loop::OwnedDisplayHandle;

use crate::app_driver::WgpuLimits;
use crate::device_loss::DeviceLoss;
use crate::render_error::{Failure, RenderStage as Stage};
#[cfg(target_os = "linux")]
use crate::split_surface::KeptMode;
use crate::{MasonryAppParams, SplitSurface};

/// Simple wrapper with convenience methods for Instance.
#[derive(Debug)]
pub(crate) struct RenderContext {
    pub(crate) instance: Instance,
    options: DeviceOptions,
    pub(crate) loss: Option<DeviceLoss>,
}

#[derive(Debug, Default)]
struct DeviceOptions {
    requested_features: Features,
    requested_limits: WgpuLimits,
    memory_hints: MemoryHints,
    renderer_premultiplied: bool,
    direct_surface: bool,
    #[cfg_attr(not(target_os = "linux"), expect(dead_code, reason = "Linux only"))]
    split_surface: SplitSurface,
}

#[derive(Debug, Clone)]
pub(crate) struct DeviceHandle {
    pub(crate) adapter: Adapter,
    pub(crate) device: Device,
    pub(crate) queue: Queue,
}

/// Resources used only when the surface requires a conversion or a renderer
/// needs texture usages beyond a color attachment.
#[derive(Debug)]
pub(crate) struct BlitTarget {
    pub(crate) view: TextureView,
    pub(crate) blitter: blit::Blitter,
    pub(crate) binding: wgpu::BindGroup,
}

/// Combination of surface and its configuration.
#[derive(Debug)]
pub(crate) struct RenderSurface {
    pub(crate) surface: Surface<'static>,
    pub(crate) config: SurfaceConfiguration,
    pub(crate) intermediate: Option<BlitTarget>,
    pub(crate) reconfigure: bool,
    pub(crate) retrying_timeout: bool,
    /// Whether the surface offers the `Mailbox` present mode.
    #[cfg(target_os = "linux")]
    pub(crate) mailbox: bool,
    /// The present mode to return to after splitting the window.
    #[cfg(target_os = "linux")]
    pub(crate) kept_mode: KeptMode,
    #[cfg(target_os = "macos")]
    pub(crate) resizing: bool,
}

impl RenderContext {
    /// Creates a render context for windows on the given `display`.
    pub(crate) fn new(
        display: OwnedDisplayHandle,
        params: &MasonryAppParams,
        recover: bool,
    ) -> Self {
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
            loss: recover.then(DeviceLoss::default),
        }
    }
}

impl From<&MasonryAppParams> for DeviceOptions {
    fn from(params: &MasonryAppParams) -> Self {
        Self {
            requested_features: params.requested_features,
            requested_limits: params.requested_limits.clone(),
            memory_hints: params.memory_hints.clone(),
            renderer_premultiplied: params.renderer_alpha_type
                == ImageAlphaType::AlphaPremultiplied,
            direct_surface: params.direct_surface_rendering,
            split_surface: params.split_surface,
        }
    }
}

impl DeviceOptions {
    fn can_render_directly(
        &self,
        formats: &[TextureFormat],
        transparent: bool,
        alpha: CompositeAlphaMode,
    ) -> bool {
        use CompositeAlphaMode::{Opaque, PostMultiplied, PreMultiplied};

        // Opaque composition ignores alpha, so premultiplied RGB already
        // matches the blitter's result over black. Avoid guessing for Inherit.
        self.direct_surface
            && formats.contains(&TextureFormat::Rgba8Unorm)
            && matches!(
                (self.renderer_premultiplied, transparent, alpha),
                (true, false, Opaque) | (true, true, PreMultiplied) | (false, true, PostMultiplied)
            )
    }

    // Prefer an explicit mode matching the renderer. WGPU's Auto only
    // considers Opaque and Inherit, neither guarantees transparency.
    fn surface_alpha(
        &self,
        transparent: bool,
        modes: &[CompositeAlphaMode],
    ) -> Result<CompositeAlphaMode, Failure> {
        use CompositeAlphaMode::{Auto, Inherit, Opaque, PostMultiplied, PreMultiplied};
        let (preferred, alternate) = if self.renderer_premultiplied {
            (PreMultiplied, PostMultiplied)
        } else {
            (PostMultiplied, PreMultiplied)
        };
        let preference = if transparent {
            [preferred, alternate, Inherit, Opaque, Auto]
        } else {
            [Opaque, Inherit, preferred, alternate, Auto]
        };
        preference
            .into_iter()
            .find(|mode| modes.contains(mode))
            .ok_or_else(|| Stage::Format.failed("no supported surface alpha mode"))
    }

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
    // Opted-in renderers can submit with an acquired image. Use that
    // ordering even if a surface needs conversion: repair can change its
    // format, and a frame source can only be consumed once.
    pub(crate) fn paint_before_acquire(&self) -> bool {
        self.loss.is_some() && !self.options.direct_surface
    }

    /// How windows may use two surfaces.
    #[cfg(target_os = "linux")]
    pub(crate) fn split_surface(&self) -> SplitSurface {
        self.options.split_surface
    }

    // Keep error scopes local to renderer operations. WGPU reports device
    // loss separately, sometimes synchronously during the operation itself.
    pub(crate) fn checked<T>(
        &self,
        device: &Device,
        stage: Stage,
        call: impl FnOnce() -> T,
    ) -> Result<T, Failure> {
        if self.loss.is_none() {
            return Ok(call());
        }
        self.caught(device, stage, call)
    }

    /// Like [`Self::checked`], but report errors even if the application
    /// didn't ask for recovery. WGPU panics on them otherwise.
    pub(crate) fn caught<T>(
        &self,
        device: &Device,
        stage: Stage,
        call: impl FnOnce() -> T,
    ) -> Result<T, Failure> {
        let check_loss = || self.loss.as_ref().map_or(Ok(()), DeviceLoss::check);
        check_loss()?;
        let oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let result = call();
        // Always pop all three scopes in reverse order.
        let validation = pollster::block_on(validation.pop());
        let internal = pollster::block_on(internal.pop());
        let oom = pollster::block_on(oom.pop());
        check_loss()?;
        match oom.or(internal).or(validation) {
            Some(error) => Err(stage.failed(error)),
            None => Ok(result),
        }
    }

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
        self.checked(device, Stage::Configure, || {
            surface.configure(device, config);
        })
    }

    /// Creates a new surface for the specified window and dimensions.
    pub(crate) fn create_surface(
        &self,
        device_handle: &DeviceHandle,
        window: impl Into<wgpu::SurfaceTarget<'static>>,
        width: u32,
        height: u32,
        present_mode: PresentMode,
        transparent: bool,
    ) -> Result<RenderSurface, Failure> {
        self.create_render_surface(
            device_handle,
            self.instance
                .create_surface(window.into())
                .map_err(|e| Stage::Surface.failed(e))?,
            width,
            height,
            present_mode,
            transparent,
        )
    }

    pub(crate) fn create_render_surface(
        &self,
        device_handle: &DeviceHandle,
        surface: Surface<'static>,
        width: u32,
        height: u32,
        present_mode: PresentMode,
        transparent: bool,
    ) -> Result<RenderSurface, Failure> {
        let capabilities = surface.get_capabilities(&device_handle.adapter);

        let alpha_mode = self
            .options
            .surface_alpha(transparent, &capabilities.alpha_modes)?;
        if transparent
            && matches!(
                alpha_mode,
                CompositeAlphaMode::Opaque | CompositeAlphaMode::Auto
            )
        {
            tracing::warn!(?alpha_mode, "No transparent surface mode available");
        }
        let device = &device_handle.device;
        let direct =
            self.options
                .can_render_directly(&capabilities.formats, transparent, alpha_mode);
        let format = if direct {
            TextureFormat::Rgba8Unorm
        } else {
            surface_format(&capabilities.formats)?
        };
        tracing::debug!(?format, ?alpha_mode, direct, "Masonry surface target");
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
        self.configure_surface(device, &surface, &config)?;
        let intermediate = if direct {
            None
        } else {
            let blitter = self.checked(device, Stage::Blitter, || {
                blit::Blitter::new(
                    device,
                    format,
                    self.options.renderer_premultiplied,
                    transparent,
                    alpha_mode,
                )
            })?;
            let (view, binding) = self.create_targets(width, height, device, &blitter)?;
            Some(BlitTarget {
                view,
                blitter,
                binding,
            })
        };

        Ok(RenderSurface {
            surface,
            config,
            intermediate,
            reconfigure: false,
            retrying_timeout: false,
            #[cfg(target_os = "linux")]
            mailbox: capabilities.present_modes.contains(&PresentMode::Mailbox),
            #[cfg(target_os = "linux")]
            kept_mode: KeptMode::default(),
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
        // A failed reconfiguration discards the entire GPU backend.
        surface.config.width = width;
        surface.config.height = height;
        self.configure_surface(&device_handle.device, &surface.surface, &surface.config)?;
        if let Some(target) = &mut surface.intermediate {
            (target.view, target.binding) =
                self.create_targets(width, height, &device_handle.device, &target.blitter)?;
        }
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

    /// Keep the surface used to choose the adapter for the first window.
    pub(crate) async fn create_device(
        &self,
        window: impl Into<wgpu::SurfaceTarget<'static>>,
        hardware_only: bool,
    ) -> Result<(DeviceHandle, Surface<'static>), Failure> {
        let surface = self
            .instance
            .create_surface(window.into())
            .map_err(|e| Stage::Surface.failed(e))?;
        let compatible_surface = Some(&surface);

        // wgpu's environment helper panics when a named adapter isn't available.
        let adapter = if hardware_only {
            // Don't rely on request_adapter returning hardware first. In
            // particular, a software ICD may precede a usable physical GPU.
            let name = std::env::var("WGPU_ADAPTER_NAME")
                .ok()
                .map(|s| s.to_lowercase());
            let adapters = self
                .instance
                .enumerate_adapters(wgpu::Backends::all())
                .await;
            choose_hardware(
                adapters,
                wgpu::PowerPreference::from_env().unwrap_or_default(),
                |adapter| {
                    let info = adapter.get_info();
                    if name
                        .as_ref()
                        .is_some_and(|name| !info.name.to_lowercase().contains(name))
                        || !adapter.is_surface_supported(&surface)
                        || surface_format(&surface.get_capabilities(adapter).formats).is_err()
                    {
                        return None;
                    }
                    Some(info.device_type)
                },
            )
            .ok_or_else(|| {
                Stage::Adapter.failed(match name {
                    Some(name) => format!("no compatible physical GPU matching {name:?}"),
                    None => "no compatible integrated or discrete GPU".to_owned(),
                })
            })?
        } else if self.loss.is_none() {
            wgpu::util::initialize_adapter_from_env_or_default(&self.instance, compatible_surface)
                .await
                .map_err(|e| Stage::Adapter.failed(e))?
        } else if let Ok(name) = std::env::var("WGPU_ADAPTER_NAME") {
            let needle = name.to_lowercase();
            self.instance
                .enumerate_adapters(wgpu::Backends::all())
                .await
                .into_iter()
                .find(|adapter| {
                    adapter.is_surface_supported(&surface)
                        && adapter.get_info().name.to_lowercase().contains(&needle)
                })
                .ok_or_else(|| {
                    Stage::Adapter.failed(format!("no compatible adapter matching {name:?}"))
                })?
        } else {
            self.instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::from_env().unwrap_or_default(),
                    compatible_surface,
                    ..Default::default()
                })
                .await
                .map_err(|e| Stage::Adapter.failed(e))?
        };
        if self.loss.is_some() {
            let info = adapter.get_info();
            tracing::info!(name = %info.name, device_type = ?info.device_type, backend = ?info.backend, "Selected WGPU adapter");
        }
        let descriptor = self
            .options
            .descriptor(adapter.features(), || adapter.limits());
        let (device, queue) = adapter
            .request_device(&descriptor)
            .await
            .map_err(|e| Stage::Device.failed(e))?;

        let device_handle = DeviceHandle {
            adapter,
            device,
            queue,
        };
        Ok((device_handle, surface))
    }

    /// Classic Vello requires storage binding. Other renderers may need
    /// the blitter to convert between color formats or alpha encodings.
    fn create_targets(
        &self,
        width: u32,
        height: u32,
        device: &Device,
        blitter: &blit::Blitter,
    ) -> Result<(TextureView, wgpu::BindGroup), Failure> {
        self.checked(device, Stage::Target, || {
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
            let binding = blitter.bind(device, &target_view);
            (target_view, binding)
        })
    }
}

// Preserve enumeration order among equally preferred physical devices.
// Rejection happens here, before requesting a device or creating a renderer.
fn choose_hardware<A>(
    adapters: impl IntoIterator<Item = A>,
    preference: wgpu::PowerPreference,
    compatible_type: impl Fn(&A) -> Option<wgpu::DeviceType>,
) -> Option<A> {
    use wgpu::{DeviceType, PowerPreference};
    adapters
        .into_iter()
        .filter_map(|adapter| {
            let deprioritize = match compatible_type(&adapter)? {
                DeviceType::IntegratedGpu => preference == PowerPreference::HighPerformance,
                DeviceType::DiscreteGpu => preference == PowerPreference::LowPower,
                _ => return None,
            };
            Some((deprioritize, adapter))
        })
        .min_by_key(|(deprioritize, _)| *deprioritize)
        .map(|(_, adapter)| adapter)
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
    fn alpha_mode_depends_on_the_window_and_its_surface() {
        use CompositeAlphaMode::{Auto, Inherit, Opaque, PostMultiplied, PreMultiplied};
        let options = DeviceOptions::default();
        let both = [PreMultiplied, Opaque, PostMultiplied, Inherit];
        for (modes, opaque, transparent) in [
            (both.as_slice(), Opaque, PostMultiplied),
            (&[Inherit, Opaque, PreMultiplied], Opaque, PreMultiplied),
            (&[Opaque, Inherit], Opaque, Inherit),
            (&[Opaque], Opaque, Opaque),
            (&[Inherit], Inherit, Inherit),
            (&[Auto], Auto, Auto),
            (&[PreMultiplied], PreMultiplied, PreMultiplied),
            (&[PostMultiplied], PostMultiplied, PostMultiplied),
        ] {
            assert_eq!(options.surface_alpha(false, modes).unwrap(), opaque);
            assert_eq!(options.surface_alpha(true, modes).unwrap(), transparent);
        }
        assert_eq!(
            options.surface_alpha(true, &[]).unwrap_err().stage,
            Stage::Format
        );
    }

    #[test]
    fn premultiplied_renderers_prefer_a_matching_surface() {
        use CompositeAlphaMode::{Opaque, PostMultiplied, PreMultiplied};
        let modes = [PostMultiplied, Opaque, PreMultiplied];
        let mut options = DeviceOptions::default();
        assert_eq!(options.surface_alpha(true, &modes).unwrap(), PostMultiplied);
        options.renderer_premultiplied = true;
        assert_eq!(options.surface_alpha(true, &modes).unwrap(), PreMultiplied);
        assert_eq!(options.surface_alpha(false, &modes).unwrap(), Opaque);
        assert_eq!(
            options.surface_alpha(true, &[PostMultiplied]).unwrap(),
            PostMultiplied
        );
    }

    #[test]
    fn direct_rendering_requires_a_compatible_attachment_and_alpha() {
        use CompositeAlphaMode::{Auto, Inherit, Opaque, PostMultiplied, PreMultiplied};
        use TextureFormat::{Bgra8Unorm, Rgba8Unorm, Rgba8UnormSrgb};
        let mut options = DeviceOptions::default();
        let rgba = &[Rgba8Unorm];
        assert!(!options.can_render_directly(rgba, true, PostMultiplied));
        options.direct_surface = true;
        assert!(!options.can_render_directly(rgba, false, Opaque));
        assert!(options.can_render_directly(rgba, true, PostMultiplied));
        assert!(!options.can_render_directly(rgba, true, PreMultiplied));
        options.renderer_premultiplied = true;
        assert!(options.can_render_directly(&[Bgra8Unorm, Rgba8Unorm], false, Opaque));
        assert!(options.can_render_directly(rgba, true, PreMultiplied));
        assert!(!options.can_render_directly(&[Bgra8Unorm, Rgba8UnormSrgb], false, Opaque));
        for mode in [Auto, Inherit, PostMultiplied] {
            for transparent in [false, true] {
                assert!(!options.can_render_directly(rgba, transparent, mode));
            }
        }
        assert!(!options.can_render_directly(rgba, false, PreMultiplied));
        assert!(!options.can_render_directly(rgba, true, Opaque));
    }

    #[test]
    fn only_request_compatible_physical_devices() {
        use wgpu::DeviceType::{Cpu, DiscreteGpu, IntegratedGpu, Other, VirtualGpu};
        use wgpu::PowerPreference::{HighPerformance, LowPower, None as Any};
        let rejected = [Some(Cpu), None, Some(VirtualGpu), Some(Other)];
        let select = |items: &[Option<wgpu::DeviceType>], preference| {
            choose_hardware(items.iter().copied(), preference, |item| *item).flatten()
        };
        assert_eq!(select(&[], Any), None);
        assert_eq!(select(&rejected, Any), None);
        let mut adapters = rejected.to_vec();
        adapters.extend([Some(IntegratedGpu), Some(DiscreteGpu)]);
        assert_eq!(select(&adapters, Any), Some(IntegratedGpu));
        assert_eq!(select(&adapters, LowPower), Some(IntegratedGpu));
        assert_eq!(select(&adapters, HighPerformance), Some(DiscreteGpu));
        adapters.reverse();
        assert_eq!(select(&adapters, Any), Some(DiscreteGpu));
        assert_eq!(select(&adapters, LowPower), Some(IntegratedGpu));
    }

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
