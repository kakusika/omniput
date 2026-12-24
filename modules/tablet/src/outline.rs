//! Brief outline around the displays the tablet was just mapped to.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use origiri_theme::palette::RgbColor;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_output, wl_region::WlRegion, wl_registry,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::wp::single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1;
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

const VISIBLE_FOR: Duration = Duration::from_millis(700);
const THICKNESS: u32 = 6;
const FALLBACK_ACCENT: RgbColor = RgbColor::new(0x4c, 0x8d, 0xff);

type OutlineError = Box<dyn std::error::Error>;

/// Starts the thread that draws outlines. Each list of display names sent
/// replaces the outline still on screen.
pub fn spawn() -> Sender<Vec<String>> {
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("tablet-outline".into())
        .spawn(move || run(&rx))
        .expect("failed to spawn tablet outline thread");
    tx
}

fn run(rx: &Receiver<Vec<String>>) {
    let mut next = rx.recv().ok();
    while let Some(names) = next {
        // Dropping the connection at the end of the match removes the outline.
        next = match show(&names) {
            Ok(_connection) => match rx.recv_timeout(VISIBLE_FOR) {
                Ok(names) => Some(names),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            },
            Err(err) => {
                eprintln!("omniput-tablet: cannot outline the display: {err}");
                None
            }
        };
        if next.is_none() {
            next = rx.recv().ok();
        }
    }
}

#[derive(Default)]
struct State {
    /// Bound outputs, by registry name, with the name of the display.
    outputs: Vec<(u32, wl_output::WlOutput, Option<String>)>,
}

/// One side of an outline: a single pixel stretched over the surface.
struct Side {
    surface: WlSurface,
    viewport: WpViewport,
    pixel: WlBuffer,
}

fn show(names: &[String]) -> Result<Connection, OutlineError> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let compositor: WlCompositor = globals.bind(&qh, 1..=4, ())?;
    let layer_shell: ZwlrLayerShellV1 = globals.bind(&qh, 1..=4, ())?;
    let viewporter: WpViewporter = globals.bind(&qh, 1..=1, ())?;
    let pixels: WpSinglePixelBufferManagerV1 = globals.bind(&qh, 1..=1, ())?;

    let mut state = State::default();
    for global in globals.contents().clone_list() {
        // Version 4 is the first to report the display name.
        if global.interface == "wl_output" && global.version >= 4 {
            let output = globals.registry().bind(global.name, 4, &qh, global.name);
            state.outputs.push((global.name, output, None));
        }
    }
    queue.roundtrip(&mut state)?;

    let accent = origiri_theme::os::detect()
        .accent
        .unwrap_or(FALLBACK_ACCENT);
    let channel = |c: u8| u32::from(c) * (u32::MAX / 255);
    let targets = state
        .outputs
        .iter()
        .filter(|(_, _, name)| name.as_ref().is_some_and(|n| names.contains(n)));
    for (_, output, _) in targets {
        let (h, v) = (Anchor::Left | Anchor::Right, Anchor::Top | Anchor::Bottom);
        for (anchor, width, height) in [
            (h | Anchor::Top, 0, THICKNESS),
            (h | Anchor::Bottom, 0, THICKNESS),
            (v | Anchor::Left, THICKNESS, 0),
            (v | Anchor::Right, THICKNESS, 0),
        ] {
            let surface = compositor.create_surface(&qh, ());
            // Pointer and pen pass through.
            let region = compositor.create_region(&qh, ());
            surface.set_input_region(Some(&region));
            region.destroy();
            let side = Side {
                viewport: viewporter.get_viewport(&surface, &qh, ()),
                pixel: pixels.create_u32_rgba_buffer(
                    channel(accent.r),
                    channel(accent.g),
                    channel(accent.b),
                    u32::MAX,
                    &qh,
                    (),
                ),
                surface: surface.clone(),
            };
            let layer = layer_shell.get_layer_surface(
                &surface,
                Some(output),
                Layer::Overlay,
                "omniput-tablet-outline".to_string(),
                &qh,
                side,
            );
            layer.set_anchor(anchor);
            layer.set_size(width, height);
            // Cover panels instead of being pushed aside by them.
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            surface.commit();
        }
    }
    // The first roundtrip delivers the sizes, the second the drawn surfaces.
    queue.roundtrip(&mut state)?;
    queue.roundtrip(&mut state)?;
    Ok(conn)
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(output) = state.outputs.iter_mut().find(|(n, _, _)| n == id)
        {
            output.2 = Some(name);
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, Side> for State {
    fn event(
        _: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        side: &Side,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            layer.ack_configure(serial);
            side.viewport
                .set_destination(width.max(1) as i32, height.max(1) as i32);
            side.surface.attach(Some(&side.pixel), 0, 0);
            side.surface.damage(0, 0, i32::MAX, i32::MAX);
            side.surface.commit();
        }
    }
}

delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlRegion);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ZwlrLayerShellV1);
delegate_noop!(State: WpViewporter);
delegate_noop!(State: WpViewport);
delegate_noop!(State: WpSinglePixelBufferManagerV1);
