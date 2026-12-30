<div align="center">

# Masonry Winit

**A foundational framework for Rust GUI libraries**

[![Latest published version.](https://img.shields.io/crates/v/masonry_winit.svg)](https://crates.io/crates/masonry_winit)
[![Documentation build status.](https://img.shields.io/docsrs/masonry_winit.svg)](https://docs.rs/masonry_winit)
[![Apache 2.0 license.](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](#license)
\
[![Linebender Zulip chat.](https://img.shields.io/badge/Linebender-%23masonry-blue?logo=Zulip)](https://xi.zulipchat.com/#narrow/stream/317477-masonry)
[![GitHub Actions CI status.](https://img.shields.io/github/actions/workflow/status/linebender/xilem/ci.yml?logo=github&label=CI)](https://github.com/linebender/xilem/actions)
[![Dependency staleness status.](https://deps.rs/crate/masonry_winit/latest/status.svg)](https://deps.rs/crate/masonry_winit)

</div>

<!-- We use cargo-rdme to update the README with the contents of lib.rs.
To edit the following section, update it in lib.rs, then run:
cargo rdme --workspace-project=masonry_winit
Full documentation at https://github.com/orium/cargo-rdme -->

<!-- Intra-doc links used in lib.rs should be evaluated here.
See https://linebender.org/blog/doc-include/ for related discussion. -->

<!-- TODO: Standardise on docs.rs or crates.io pages here? -->

[winit]: https://crates.io/crates/winit

<!-- cargo-rdme start -->

This is the [Winit][winit] backend for the [Masonry][] GUI framework.

See [Masonry's documentation][] for more details, examples and resources.

## Example

```rust
use masonry::core::{ErasedAction, Widget, WidgetId, WidgetPod};
use masonry::dpi::LogicalSize;
use masonry::theme::default_property_set;
use masonry_winit::{AppDriver, DriverCtx, NewWindow, WindowId};
use masonry_winit::winit::window::Window;

struct Driver {
    // ...
}

impl AppDriver for Driver {
    fn on_action(
        &mut self,
        window_id: WindowId,
        ctx: &mut DriverCtx<'_>,
        widget_id: WidgetId,
        action: ErasedAction,
    ) {
        // ...
    }
}

fn main() {
    let main_widget = {
        // ...
    };

    let window_size = LogicalSize::new(400.0, 400.0);
    let window_attributes = Window::default_attributes()
        .with_title("My Masonry App")
        .with_resizable(true)
        .with_min_inner_size(window_size);

    let driver = Driver {
        // ...
    };
    masonry_winit::run(
        vec![NewWindow::new(
            window_attributes,
            main_widget.prepare().erased(),
        )],
        driver,
        default_property_set(),
    )
    .unwrap();
}
```

(See the Masonry documentation for more detailed examples.)

## Native presentation

The default policy uses the texture renderer supplied to `MasonryApp::new` or `run_with`.
The optional `cpu` feature adds native software presentation without changing that default.
Set `MasonryAppParams::with_renderer_policy` to choose a policy.

* `RendererPolicy::GpuOrCpu` permits any compatible WGPU adapter, including software adapters.
* `RendererPolicy::HardwareOrCpu` permits only compatible integrated or discrete GPUs.
* `RendererPolicy::Cpu` skips WGPU initialization. With the feature enabled, `MASONRY_FORCE_CPU=1` also forces this path for diagnostics.

With either fallback policy, `on_wgpu_ready` waits for a working renderer and a drawable surface.
An initial setup failure skips this callback.
A surface failure, a scoped WGPU submission or presentation error, or unexpected device loss switches every window to CPU.
Use `MasonryAppParams::with_on_cpu_fallback` to release application GPU resources before the first software frame.
Masonry keeps the software backend across suspend and resume.

Masonry owns the device-loss callback under both fallback policies.
External event loops must forward all `MasonryUserEvent` values to `MasonryApp::user_event`, even for closed windows.
The callback wakes the event loop, which ignores stale reports and requests fresh frames after recovery.
A frame interrupted by device loss or failed submission is discarded without replaying its paint source.
Masonry ignores the loss callback for explicit device destruction.
A later operation such as surface acquisition can still fail and trigger fallback.
A private user event lets the first CPU frame commit even if a failed Wayland presentation blocks normal redraws.
Windows suspended during recovery get a fresh frame on resume.

Recovery policies skip the blocking device wait and normally render offscreen before acquiring a swapchain image.
Renderers that only require a color attachment can opt into `MasonryAppParams::with_direct_surface_rendering`.
They acquire before painting and bypass the intermediate texture and blit on compatible surfaces.
Masonry explicitly destroys the acquired texture after presentation or discard to release Vulkan semaphore references left behind by WGPU 30 on an invalid device.
This mitigation depends on WGPU's texture cleanup behavior.
Recovery requires WGPU to report the failure and return control to Masonry.
It cannot cover silent presentation failures, driver hangs, or panics inside WGPU or the driver.

Both backends stream the same paint source.
Software windows composite over opaque black.
External GPU images, backdrop filters and some filter graphs are unsupported by the CPU renderer.
A software presentation error is logged and schedules at most one automatic redraw until a successful frame.

[Masonry's documentation]: https://docs.rs/masonry
[Masonry]: https://crates.io/crates/masonry

<!-- cargo-rdme end -->

## Minimum supported Rust Version (MSRV)

This version of Masonry Winit has been verified to compile with **Rust 1.96** and later.

Future versions of Masonry Winit might increase the Rust version requirement.
It will not be treated as a breaking change and as such can even happen with small patch releases.

## Community

Discussion of Masonry Winit development happens in the [Linebender Zulip](https://xi.zulipchat.com/), specifically the [#masonry channel](https://xi.zulipchat.com/#narrow/stream/317477-masonry).
All public content can be read without logging in.

Contributions are welcome by pull request.
The [Rust code of conduct] applies.

## License

Licensed under the Apache License, Version 2.0 ([LICENSE](LICENSE) or <http://www.apache.org/licenses/LICENSE-2.0>)

[Rust code of conduct]: https://www.rust-lang.org/policies/code-of-conduct
