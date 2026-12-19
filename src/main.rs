mod render;

use std::{
    error::Error,
    process::Command,
    time::{Duration, Instant},
};

use ab_glyph::FontVec;
use render::{Atlas, Cell, DIRTY};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm, delegate_simple,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::EventLoop,
        calloop_wayland_source::WaylandSource,
        client::{
            Connection, Dispatch, QueueHandle,
            globals::registry_queue_init,
            protocol::{wl_output, wl_shm, wl_surface::WlSurface},
        },
        protocols::wp::viewporter::client::{
            wp_viewport::{self, WpViewport},
            wp_viewporter::WpViewporter,
        },
    },
    registry::{ProvidesRegistryState, RegistryState, SimpleGlobal},
    registry_handlers,
    shell::{
        WaylandSurface,
        wlr_layer::{Anchor, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
};

const FPS: u32 = 12;
const CELL_HEIGHT: f64 = 20.0; // logical pixels

fn load_font() -> Result<FontVec, Box<dyn Error>> {
    let out = Command::new("fc-match").args(["-f", "%{file}\n%{index}", "monospace:bold"]).output()?;
    let text = String::from_utf8(out.stdout)?;
    let (path, index) = text.split_once('\n').ok_or("fc-match found no monospace font")?;
    // The low 16 bits pick the face; the rest is a variable-font instance.
    let face = index.trim().parse::<u32>()? & 0xFFFF;
    Ok(FontVec::try_from_vec_and_index(std::fs::read(path)?, face)?)
}

fn main() -> Result<(), Box<dyn Error>> {
    let font = load_font()?;
    let conn = Connection::connect_to_env()?;
    let (globals, queue) = registry_queue_init(&conn)?;
    let qh = queue.handle();
    let shm = Shm::bind(&globals, &qh)?;

    let mut app = App {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        compositor: CompositorState::bind(&globals, &qh)?,
        layer_shell: LayerShell::bind(&globals, &qh)
            .map_err(|_| "this compositor has no wlr-layer-shell (GNOME does not support it)")?,
        viewporter: SimpleGlobal::bind(&globals, &qh)?,
        pool: SlotPool::new(1920 * 1080 * 4, &shm)?,
        shm,
        font,
        start: Instant::now(),
        panels: Vec::new(),
    };

    let mut events = EventLoop::try_new()?;
    WaylandSource::new(conn, queue).insert(events.handle())?;
    loop {
        // shortcut: pausing relies on the compositor withholding frame callbacks, which KWin does not do
        // for covered surfaces; track fullscreen windows if that cost matters.
        let due = app.panels.iter().filter_map(|p| p.due).min();
        events.dispatch(due.map(|d| d.saturating_duration_since(Instant::now())), &mut app)?;
        app.draw_due(&qh)?;
    }
}

struct App {
    registry: RegistryState,
    outputs: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    viewporter: SimpleGlobal<WpViewporter, 1>,
    pool: SlotPool,
    shm: Shm,
    font: FontVec,
    start: Instant,
    panels: Vec<Panel>,
}

/// The wallpaper on one monitor.
struct Panel {
    output: wl_output::WlOutput,
    layer: LayerSurface,
    viewport: WpViewport,
    logical: (u32, u32),
    /// When to draw next; None while waiting for the compositor's frame callback.
    due: Option<Instant>,
    grid: Option<Grid>,
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.viewport.destroy();
    }
}

struct Grid {
    atlas: Atlas,
    size: (usize, usize),
    cols: usize,
    rows: usize,
    /// Each buffer remembers what it holds, since they take turns and lag behind the screen.
    buffers: Vec<(Buffer, Vec<Cell>)>,
}

impl App {
    /// (Re)builds a panel's grid at the monitor's native resolution, so fractional scaling stays sharp.
    fn resize(&mut self, i: usize) {
        let panel = &mut self.panels[i];
        let (lw, lh) = panel.logical;
        let Some(info) = self.outputs.info(&panel.output) else { return };
        let Some(mode) = info.modes.iter().find(|m| m.current) else { return };
        if lw == 0 || lh == 0 {
            return;
        }
        use wl_output::Transform::*;
        let (mw, mh) = (mode.dimensions.0 as usize, mode.dimensions.1 as usize);
        let size = if matches!(info.transform, _90 | _270 | Flipped90 | Flipped270) { (mh, mw) } else { (mw, mh) };
        panel.viewport.set_destination(lw as i32, lh as i32);

        let cell_h = (CELL_HEIGHT * size.1 as f64 / f64::from(lh)).round().max(1.0) as usize;
        if panel.grid.as_ref().is_some_and(|g| g.size == size && g.atlas.cell_h == cell_h) {
            return;
        }
        let atlas = Atlas::new(&self.font, cell_h);
        let cols = size.0.div_ceil(atlas.cell_w);
        let rows = size.1.div_ceil(cell_h);
        panel.grid = Some(Grid { atlas, size, cols, rows, buffers: Vec::new() });
        panel.due = Some(Instant::now());
    }

    fn draw_due(&mut self, qh: &QueueHandle<Self>) -> Result<(), Box<dyn Error>> {
        let now = Instant::now();
        let tick = (self.start.elapsed().as_secs_f64() * f64::from(FPS)) as u64;
        for panel in self.panels.iter_mut().filter(|p| p.due.is_some_and(|d| d <= now)) {
            let Some(grid) = &mut panel.grid else { continue };
            let (w, h) = grid.size;

            let free = match grid.buffers.iter().position(|(b, _)| b.canvas(&mut self.pool).is_some()) {
                Some(i) => i,
                None if grid.buffers.len() < 3 => {
                    let (buffer, _) =
                        self.pool.create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Xrgb8888)?;
                    grid.buffers.push((buffer, vec![DIRTY; grid.cols * grid.rows]));
                    grid.buffers.len() - 1
                }
                None => {
                    panel.due = Some(now + Duration::from_secs(1) / FPS);
                    continue;
                }
            };

            let (cols, rows) = (grid.cols, grid.rows);
            let next: Vec<Cell> = (0..cols * rows)
                .map(|i| render::rain((i % cols) as u32, (i / cols) as u32, rows as u32, tick))
                .collect();

            let (buffer, shown) = &mut grid.buffers[free];
            let canvas = buffer.canvas(&mut self.pool).ok_or("free buffer became busy")?;
            grid.atlas.paint(canvas, grid.size, cols, shown, &next);

            let surface = panel.layer.wl_surface();
            // Whole surface on purpose: on KWin, precise damage (~450 rects a frame) cost twice the CPU.
            surface.damage_buffer(0, 0, w as i32, h as i32);
            buffer.attach_to(surface)?;
            surface.frame(qh, surface.clone());
            panel.layer.commit();
            panel.due = None;
        }
        Ok(())
    }
}

impl CompositorHandler for App {
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &WlSurface, _: u32) {
        // Wait for the next tick boundary, so all monitors redraw in the same wakeup.
        let frame = Duration::from_secs(1) / FPS;
        let ticks = self.start.elapsed().as_nanos() / frame.as_nanos() + 1;
        if let Some(panel) = self.panels.iter_mut().find(|p| p.layer.wl_surface() == surface) {
            panel.due = Some(self.start + frame * ticks as u32);
        }
    }
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: i32) {}
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: wl_output::Transform) {}
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }

    fn new_output(&mut self, _: &Connection, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        let surface = self.compositor.create_surface(qh);
        // Empty input region: clicks fall through to the real desktop.
        if let Ok(region) = Region::new(&self.compositor) {
            surface.set_input_region(Some(region.wl_region()));
        }
        let viewport = self.viewporter.get().expect("bound at startup").get_viewport(&surface, qh, ());
        let layer =
            self.layer_shell.create_layer_surface(qh, surface, Layer::Background, Some("asciiwall"), Some(&output));
        layer.set_anchor(Anchor::all());
        layer.set_exclusive_zone(-1); // extend under panels
        layer.commit();
        self.panels.push(Panel { output, layer, viewport, logical: (0, 0), due: None, grid: None });
    }

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        if let Some(i) = self.panels.iter().position(|p| p.output == output) {
            self.resize(i);
        }
    }

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        self.panels.retain(|p| p.output != output);
    }
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        self.panels.retain(|p| p.layer != *layer);
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        if let Some(i) = self.panels.iter().position(|p| p.layer == *layer) {
            self.panels[i].logical = configure.new_size;
            self.resize(i);
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl AsMut<SimpleGlobal<WpViewporter, 1>> for App {
    fn as_mut(&mut self) -> &mut SimpleGlobal<WpViewporter, 1> {
        &mut self.viewporter
    }
}

impl Dispatch<WpViewport, ()> for App {
    fn event(_: &mut Self, _: &WpViewport, _: wp_viewport::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState];
}

delegate_compositor!(App);
delegate_output!(App);
delegate_shm!(App);
delegate_layer!(App);
delegate_registry!(App);
delegate_simple!(App, WpViewporter, 1);
