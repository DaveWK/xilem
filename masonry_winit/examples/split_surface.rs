// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! A window that can draw into two surfaces, with content across the seam.
//!
//! The first argument selects the mode: `off`, `auto` or `force`. The counter
//! advances with every frame. A second argument stops it at that number, which
//! makes the final image reproducible.
//!
//! This only does something on Linux. Splitting also needs Wayland, and the
//! window looks the same on X11, where it always has one surface.

#[cfg(target_os = "linux")]
mod example {
    use masonry::accesskit::{Node, Role};
    use masonry::core::{
        AccessCtx, ChildrenIds, ErasedAction, LayoutCtx, MeasureCtx, NoAction, PaintCtx,
        PropertiesMut, PropertiesRef, RegisterCtx, StyleProperty, Update, UpdateCtx, Widget,
        WidgetId, render_text,
    };
    use masonry::imaging::{BlurredRoundedRect, Composite, Painter};
    use masonry::kurbo::{Affine, Axis, Rect, Size};
    use masonry::layout::{AsUnit, LenReq, Length};
    use masonry::palette::css;
    use masonry::peniko::ImageAlphaType;
    use masonry::theme::default_property_set;
    use masonry_winit::winit::window::Window;
    use masonry_winit::{
        AppDriver, DriverCtx, EventLoop, MasonryAppParams, NewWindow, RendererPolicy, SplitSurface,
        WindowId, run_with,
    };

    struct Driver;

    impl AppDriver for Driver {
        fn on_action(&mut self, _: WindowId, _: &mut DriverCtx<'_>, _: WidgetId, _: ErasedAction) {}
    }

    struct Scene {
        frames: u64,
        last: Option<u64>,
    }

    impl Widget for Scene {
        type Action = NoAction;

        fn on_anim_frame(
            &mut self,
            ctx: &mut UpdateCtx<'_>,
            _: &mut PropertiesMut<'_>,
            _interval: u64,
        ) {
            if self.last.is_none_or(|last| self.frames < last) {
                self.frames += 1;
                ctx.request_anim_frame();
                ctx.request_paint_only();
            }
        }

        fn update(&mut self, ctx: &mut UpdateCtx<'_>, _: &mut PropertiesMut<'_>, event: &Update) {
            if matches!(event, Update::WidgetAdded) {
                ctx.request_anim_frame();
            }
        }

        fn register_children(&mut self, _: &mut RegisterCtx<'_>) {}

        fn measure(
            &mut self,
            _: &mut MeasureCtx<'_>,
            _: &PropertiesRef<'_>,
            _: Axis,
            len_req: LenReq,
            _: Option<Length>,
        ) -> Length {
            match len_req {
                LenReq::MinContent | LenReq::MaxContent => 100.0.px(),
                LenReq::FitContent(space) => space,
            }
        }

        fn layout(&mut self, _: &mut LayoutCtx<'_>, _: &PropertiesRef<'_>, _: Size) {}

        fn paint(
            &mut self,
            ctx: &mut PaintCtx<'_>,
            _: &PropertiesRef<'_>,
            painter: &mut Painter<'_>,
        ) {
            let area = ctx.content_box();
            painter.fill(area, css::MIDNIGHT_BLUE).draw();
            // The seam is close to the middle, whichever way the window splits.
            painter.blurred_rounded_rect(BlurredRoundedRect {
                transform: Affine::IDENTITY,
                rect: Rect::from_center_size(area.center(), area.size() * 0.5),
                color: css::CORAL,
                radius: 24.0,
                std_dev: 16.0,
                composite: Composite::default(),
            });

            let line = "Text across the seam. ".repeat(12);
            let text = format!("Frame {}\n{}", self.frames, [line.as_str(); 12].join("\n"));
            let (fonts, layouts) = ctx.text_contexts();
            let mut builder = layouts.ranged_builder(fonts, &text, 1.0, true);
            builder.push_default(StyleProperty::FontSize(20.0));
            let mut layout = builder.build(&text);
            layout.break_all_lines(None);
            let origin = Affine::translate((16.0, 16.0));
            render_text(painter, origin, &layout, &[css::WHITE.into()], true);
        }

        fn accessibility_role(&self) -> Role {
            Role::Image
        }

        fn accessibility(&mut self, _: &mut AccessCtx<'_>, _: &PropertiesRef<'_>, node: &mut Node) {
            node.set_label("A blurred shape behind text");
        }

        fn children_ids(&self) -> ChildrenIds {
            ChildrenIds::new()
        }
    }

    pub(super) fn main() {
        let mut args = std::env::args().skip(1);
        let mode = match args.next().as_deref() {
            None | Some("off") => SplitSurface::Off,
            Some("auto") => SplitSurface::Auto,
            Some("force") => SplitSurface::Force,
            Some(other) => panic!("expected off, auto or force, not {other:?}"),
        };
        let last = args.next().map(|last| last.parse().expect("a number"));
        let scene = Scene { frames: 0, last };
        let window = NewWindow::new(
            Window::default_attributes().with_title("Split surface"),
            scene.prepare().erased(),
        );
        // Vello GPU writes premultiplied color to any render attachment.
        let mut params = MasonryAppParams::default()
            .with_renderer_alpha_type(ImageAlphaType::AlphaPremultiplied)
            .with_direct_surface_rendering(true)
            .with_split_surface(mode);
        // This needs the `cpu` feature.
        if RendererPolicy::GpuOrCpu.is_supported() {
            params = params.with_renderer_policy(RendererPolicy::GpuOrCpu);
        }
        run_with::<imaging_vello_gpu::VelloGpuRenderer, _>(
            params,
            EventLoop::with_user_event().build().unwrap(),
            vec![window],
            Driver,
            default_property_set(),
        )
        .unwrap();
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    example::main();
}
