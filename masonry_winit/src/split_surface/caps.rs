// Copyright 2026 the Xilem Authors
// SPDX-License-Identifier: Apache-2.0

//! Finds the largest compressed surface that the driver and compositor share.

#![expect(
    unsafe_code,
    reason = "Vulkan queries, winit's Wayland connection and the compositor's format table need it"
)]

use std::error::Error;
use std::fs::File;
use std::os::fd::OwnedFd;

use ash::{ext, vk};
use memmap2::{Mmap, MmapOptions};
use wayland_client::backend::Backend;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_feedback_v1::{
    self, ZwpLinuxDmabufFeedbackV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;
use winit::raw_window_handle::{DisplayHandle, HasDisplayHandle, RawDisplayHandle};

type Result<T, E = Box<dyn Error>> = std::result::Result<T, E>;

/// The largest size of each compressed modifier that both the driver and the
/// compositor support for `format`, with and without alpha.
///
/// This blocks on the compositor and can leave a registry behind there, so call it
/// once per device. The list is empty if anything is missing or fails, and the log
/// says why.
///
/// This does not compare the compositor's main device with `adapter`. With two AMD
/// GPUs, a window could be split without a benefit.
pub(super) fn compressed_extents(
    adapter: &wgpu::Adapter,
    display: &impl HasDisplayHandle,
    format: wgpu::TextureFormat,
) -> Vec<(u32, u32)> {
    query(adapter, display, format).unwrap_or_else(|reason| {
        tracing::info!(%reason, ?format, "Windows cannot use two surfaces");
        Vec::new()
    })
}

fn query(
    adapter: &wgpu::Adapter,
    display: &impl HasDisplayHandle,
    format: wgpu::TextureFormat,
) -> Result<Vec<(u32, u32)>> {
    let (format, fourccs) = native_formats(format).ok_or("unsupported surface format")?;
    let driver = driver_extents(adapter, format)?;
    if driver.is_empty() {
        return Err("the driver has no compressed modifier".into());
    }
    let extents = shared_by_both(
        &driver,
        &compositor_formats(display.display_handle()?)?,
        fourccs,
    );
    if extents.is_empty() {
        return Err("the compositor accepts no compressed modifier of the driver".into());
    }
    Ok(extents)
}

/// The Vulkan format, and the DRM formats with and without alpha that Mesa
/// chooses between for a transparent or opaque window.
fn native_formats(format: wgpu::TextureFormat) -> Option<(vk::Format, [u32; 2])> {
    let (format, fourccs) = match format {
        wgpu::TextureFormat::Rgba8Unorm => (vk::Format::R8G8B8A8_UNORM, [b"AB24", b"XB24"]),
        wgpu::TextureFormat::Bgra8Unorm => (vk::Format::B8G8R8A8_UNORM, [b"AR24", b"XR24"]),
        _ => return None,
    };
    Some((format, fourccs.map(|code| u32::from_le_bytes(*code))))
}

/// Whether a DRM format modifier is AMD's and has delta color compression.
fn is_amd_dcc(modifier: u64) -> bool {
    const AMD: u64 = 0x02;
    const DCC: u64 = 1 << 13;
    modifier >> 56 == AMD && modifier & DCC != 0
}

/// The extents of the driver's modifiers that the compositor lists for `fourcc`.
fn shared(driver: &[(u64, (u32, u32))], compositor: &[(u32, u64)], fourcc: u32) -> Vec<(u32, u32)> {
    driver
        .iter()
        .filter(|(modifier, _)| compositor.contains(&(fourcc, *modifier)))
        .map(|&(_, extent)| extent)
        .collect()
}

/// The extents of the driver's modifiers that the compositor lists for both formats.
fn shared_by_both(
    driver: &[(u64, (u32, u32))],
    compositor: &[(u32, u64)],
    [first, second]: [u32; 2],
) -> Vec<(u32, u32)> {
    let mut driver = driver.to_vec();
    driver.retain(|&entry| !shared(&[entry], compositor, first).is_empty());
    shared(&driver, compositor, second)
}

/// The compressed modifiers that RADV can render to, with their largest sizes.
fn driver_extents(adapter: &wgpu::Adapter, format: vk::Format) -> Result<Vec<(u64, (u32, u32))>> {
    // SAFETY: Only properties are read through the guard. Nothing is destroyed.
    let adapter = unsafe { adapter.as_hal::<wgpu::hal::api::Vulkan>() }
        .ok_or("the adapter does not use Vulkan")?;
    let device = adapter.physical_device_capabilities();
    if !device.is_driver(vk::DriverId::MESA_RADV) {
        return Err("the driver is not RADV".into());
    }
    if !device.supports_extension(ext::image_drm_format_modifier::NAME) {
        return Err("the driver has no DRM format modifiers".into());
    }
    // wgpu asks for Vulkan 1.3 from every loader that supports 1.1.
    let instance = adapter.shared_instance();
    let version = instance
        .instance_api_version()
        .min(device.properties().api_version);
    if version < vk::API_VERSION_1_1 {
        return Err("Vulkan 1.1 is not available".into());
    }
    let instance = instance.raw_instance();
    let device = adapter.raw_physical_device();

    let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
    let mut properties = vk::FormatProperties2::default().push_next(&mut list);
    // SAFETY: The instance and physical device belong to the live adapter. Both
    // support Vulkan 1.1, so this command is loaded, and a physical device query
    // may use a device extension that is supported but not enabled. The list
    // has no array yet, so the driver writes only the count.
    unsafe { instance.get_physical_device_format_properties2(device, format, &mut properties) };
    let count = list.drm_format_modifier_count as usize;

    let mut modifiers = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
        .drm_format_modifier_properties(&mut modifiers);
    let mut properties = vk::FormatProperties2::default().push_next(&mut list);
    // SAFETY: As above. The array holds as many elements as the list says, and
    // outlives the call.
    unsafe { instance.get_physical_device_format_properties2(device, format, &mut properties) };
    let count = list.drm_format_modifier_count as usize;
    modifiers.truncate(count);

    let mut extents = Vec::new();
    for modifier in modifiers.iter().map(|entry| entry.drm_format_modifier) {
        if !is_amd_dcc(modifier) {
            continue;
        }
        // Mesa checks the same properties before it offers a modifier for the
        // images of a swapchain.
        let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(format)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .push_next(&mut modifier_info);
        let mut properties = vk::ImageFormatProperties2::default();
        // SAFETY: As above. The modifier tiling comes with its required
        // structure, and exclusive sharing needs no queue families.
        let result = unsafe {
            instance.get_physical_device_image_format_properties2(device, &info, &mut properties)
        };
        match result {
            Ok(()) => {
                let extent = properties.image_format_properties.max_extent;
                extents.push((modifier, (extent.width, extent.height)));
            }
            Err(vk::Result::ERROR_FORMAT_NOT_SUPPORTED) => {}
            Err(error) => return Err(format!("the driver's size limit is unknown: {error}").into()),
        }
    }
    Ok(extents)
}

/// The formats and modifiers in every tranche of the default dmabuf feedback.
fn compositor_formats(display: DisplayHandle<'_>) -> Result<Vec<(u32, u64)>> {
    let RawDisplayHandle::Wayland(handle) = display.as_raw() else {
        return Err("the display is not Wayland".into());
    };
    // SAFETY: The handle borrows a live display. The backend and its private
    // queue are dropped before this function returns, and take every proxy they
    // created with them. If the compositor lacks `wl_fixes`, its side of the
    // registry stays until winit closes the connection.
    let backend = unsafe { Backend::from_foreign_display(handle.display.as_ptr().cast()) };
    let (globals, mut queue) = registry_queue_init(&Connection::from_backend(backend))?;
    let formats = read_feedback(&globals, &mut queue);
    globals.destroy();
    formats
}

fn read_feedback(
    globals: &GlobalList,
    queue: &mut EventQueue<Feedback>,
) -> Result<Vec<(u32, u64)>> {
    // Version 4 introduced the feedback. Nothing newer is needed.
    let dmabuf: ZwpLinuxDmabufV1 = globals
        .bind(&queue.handle(), 4..=4, ())
        .map_err(|error| format!("cannot use linux-dmabuf version 4: {error}"))?;
    let object = dmabuf.get_default_feedback(&queue.handle(), ());
    let mut feedback = Feedback::default();
    // The compositor sends the feedback when it creates the object, before it
    // answers the first roundtrip. The second allows for a late one.
    let mut result = Ok(0);
    for _ in 0..2 {
        if result.is_ok() && !feedback.done && feedback.error.is_none() {
            result = queue.roundtrip(&mut feedback);
        }
    }
    object.destroy();
    dmabuf.destroy();
    result?;
    match feedback {
        Feedback {
            error: Some(error), ..
        } => Err(error),
        Feedback { done: false, .. } => Err("the compositor sent no dmabuf feedback".into()),
        Feedback { formats, .. } => Ok(formats),
    }
}

/// The first complete set of parameters from the compositor.
#[derive(Default)]
struct Feedback {
    table: Option<Mmap>,
    formats: Vec<(u32, u64)>,
    error: Option<Box<dyn Error>>,
    done: bool,
}

impl Feedback {
    fn update(&mut self, event: zwp_linux_dmabuf_feedback_v1::Event) -> Result<()> {
        use zwp_linux_dmabuf_feedback_v1::Event;
        match event {
            Event::FormatTable { fd, size } => self.table = Some(map_table(fd, size)?),
            Event::TrancheFormats { indices } => {
                let table = self.table.as_ref().ok_or("the format table is missing")?;
                self.formats.extend(listed(table, &indices)?);
            }
            Event::Done => self.done = true,
            _ => {}
        }
        Ok(())
    }
}

/// Map the compositor's format table. The descriptor is closed on return.
fn map_table(fd: OwnedFd, size: u32) -> Result<Mmap> {
    let file = File::from(fd);
    if file.metadata()?.len() < u64::from(size) {
        return Err("the format table is shorter than announced".into());
    }
    // SAFETY: The file covers the whole mapping, which is private and read-only.
    // Nothing here writes to the file, and the protocol forbids the compositor
    // to change it after sending it.
    Ok(unsafe {
        MmapOptions::new()
            .len(size as usize)
            .map_copy_read_only(&file)
    }?)
}

/// The formats and modifiers at `indices` of the format table.
///
/// The table is an array of 16-byte entries: a format, padding and a modifier.
/// The indices are 16 bits each. Both use native endianness.
fn listed(table: &[u8], indices: &[u8]) -> Result<Vec<(u32, u64)>, &'static str> {
    let (entries, []) = table.as_chunks::<16>() else {
        return Err("the format table is truncated");
    };
    let (indices, []) = indices.as_chunks::<2>() else {
        return Err("the format indices are truncated");
    };
    indices
        .iter()
        .map(|&index| {
            let entry = entries
                .get(usize::from(u16::from_ne_bytes(index)))
                .ok_or("a format index is out of range")?;
            let [a, b, c, d, _, _, _, _, modifier @ ..] = *entry;
            Ok((
                u32::from_ne_bytes([a, b, c, d]),
                u64::from_ne_bytes(modifier),
            ))
        })
        .collect()
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for Feedback {
    fn event(
        feedback: &mut Self,
        _: &ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if !feedback.done && feedback.error.is_none() {
            feedback.error = feedback.update(event).err();
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Feedback {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

// Its events only describe versions before 4.
delegate_noop!(Feedback: ignore ZwpLinuxDmabufV1);

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::zwp_linux_dmabuf_feedback_v1::Event;
    use super::{
        Feedback, driver_extents, is_amd_dcc, listed, map_table, native_formats, shared,
        shared_by_both,
    };

    const DCC: u64 = 0x0200_0000_0096_bb02;
    const TILED: u64 = 0x0200_0000_0080_1b02;
    const INVALID: u64 = 0x00ff_ffff_ffff_ffff;
    const ALPHA: u32 = u32::from_le_bytes(*b"AB24");
    const OPAQUE: u32 = u32::from_le_bytes(*b"XB24");

    fn table(entries: &[(u32, u64)]) -> Vec<u8> {
        let entry = |&(fourcc, modifier): &(u32, u64)| {
            let mut bytes = [0xaa; 16];
            bytes[..4].copy_from_slice(&fourcc.to_ne_bytes());
            bytes[8..].copy_from_slice(&modifier.to_ne_bytes());
            bytes
        };
        entries.iter().flat_map(entry).collect()
    }

    fn indices(indices: &[u16]) -> Vec<u8> {
        indices
            .iter()
            .flat_map(|index| index.to_ne_bytes())
            .collect()
    }

    #[test]
    fn only_amd_modifiers_with_dcc_are_compressed() {
        assert!(is_amd_dcc(DCC));
        // The same bits from another vendor mean something else.
        let other_vendor = DCC ^ (0x03 << 56);
        for modifier in [TILED, 0, INVALID, other_vendor] {
            assert!(!is_amd_dcc(modifier), "{modifier:#018x}");
        }
    }

    #[test]
    fn a_modifier_must_be_listed_for_the_same_format() {
        let driver = [(DCC, (2560, 2560)), (DCC + 1, (4096, 1024))];
        let compositor = [(OPAQUE, DCC), (ALPHA, DCC + 1), (ALPHA, TILED)];
        assert_eq!(shared(&driver, &compositor, ALPHA), [(4096, 1024)]);
        assert_eq!(shared(&driver, &compositor, OPAQUE), [(2560, 2560)]);
        assert_eq!(shared(&driver, &[], ALPHA), []);
    }

    #[test]
    fn a_modifier_must_be_listed_with_and_without_alpha() {
        let driver = [(DCC, (2560, 2560)), (DCC + 1, (4096, 1024))];
        let formats = [ALPHA, OPAQUE];
        let mut compositor = vec![(ALPHA, DCC), (OPAQUE, DCC + 1)];
        assert_eq!(shared_by_both(&driver, &compositor, formats), []);
        // Several tranches can list the same pair.
        compositor.extend([(OPAQUE, DCC), (OPAQUE, DCC)]);
        assert_eq!(
            shared_by_both(&driver, &compositor, formats),
            [(2560, 2560)]
        );
    }

    #[test]
    fn a_tranche_selects_entries_of_the_format_table() {
        let table = table(&[(ALPHA, DCC), (OPAQUE, TILED), (OPAQUE, INVALID)]);
        assert_eq!(
            listed(&table, &indices(&[2, 0])).unwrap(),
            [(OPAQUE, INVALID), (ALPHA, DCC)]
        );
        assert_eq!(listed(&table, &[]).unwrap(), []);
    }

    #[test]
    fn malformed_feedback_is_rejected() {
        let table = table(&[(ALPHA, DCC), (OPAQUE, TILED)]);
        assert!(listed(&table, &indices(&[1])).is_ok());
        // An index out of range, even after a valid one.
        assert!(listed(&table, &indices(&[0, 2])).is_err());
        assert!(listed(&table, &indices(&[u16::MAX])).is_err());
        assert!(listed(&[], &indices(&[0])).is_err());
        // A truncated table and half an index.
        assert!(listed(&table[..31], &indices(&[0])).is_err());
        assert!(listed(&table, &[0, 0, 0]).is_err());
        // Indices before any table.
        let formats = Event::TrancheFormats { indices: vec![] };
        assert!(Feedback::default().update(formats).is_err());
    }

    #[test]
    fn a_format_table_must_be_as_long_as_announced() {
        let open = || File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap();
        let contents = include_bytes!("../../Cargo.toml");
        let size = contents.len() as u32;
        assert_eq!(map_table(open().into(), size).unwrap()[..], contents[..]);
        assert!(map_table(open().into(), size + 1).is_err());
        assert!(map_table(open().into(), u32::MAX).is_err());
        assert!(map_table(open().into(), 0).unwrap().is_empty());
    }

    #[test]
    #[ignore = "needs a Radeon RX 5700 XT"]
    fn radeon_reports_its_limit() {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::VULKAN;
        let instance = wgpu::Instance::new(descriptor);
        let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN));
        let (format, _) = native_formats(wgpu::TextureFormat::Rgba8Unorm).unwrap();
        let mut errors = Vec::new();
        let extents = adapters.iter().find_map(|adapter| {
            driver_extents(adapter, format)
                .map_err(|error| errors.push(format!("{}: {error}", adapter.get_info().name)))
                .ok()
        });
        let extents = extents.unwrap_or_else(|| panic!("no adapter reports limits: {errors:?}"));
        assert_eq!(extents, [(DCC, (2560, 2560))]);
    }
}
