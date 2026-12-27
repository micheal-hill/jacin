//! Pictures on top of the applications (layer-shell), which clicks go through

use tiny_skia::Pixmap;
use wayland_client::QueueHandle;
use wayland_client::protocol::{wl_compositor, wl_output, wl_shm, wl_surface};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use super::text_render::{copy_pixmap_to_shm, create_shm_pool};
use crate::State;

struct Surface {
    surface: wl_surface::WlSurface,
    layer: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    output: Option<wl_output::WlOutput>,
    size: (u32, u32),
    /// The compositor knows the size: a picture can be attached
    configured: bool,
    /// The last picture and its position, to attach once configured
    picture: (Pixmap, (i32, i32)),
}

pub struct Overlay {
    compositor: wl_compositor::WlCompositor,
    shell: zwlr_layer_shell_v1::ZwlrLayerShellV1,
    shm: wl_shm::WlShm,
    name: &'static str,
    surface: Option<Surface>,
}

impl Overlay {
    pub fn new(
        compositor: &wl_compositor::WlCompositor,
        shell: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
        shm: &wl_shm::WlShm,
        name: &'static str,
    ) -> Self {
        Self {
            compositor: compositor.clone(),
            shell: shell.clone(),
            shm: shm.clone(),
            name,
            surface: None,
        }
    }

    /// Show a picture at a position on an output
    pub fn show(
        &mut self,
        output: Option<&wl_output::WlOutput>,
        position: (i32, i32),
        pixmap: Pixmap,
        qh: &QueueHandle<State>,
    ) {
        let size = (pixmap.width(), pixmap.height());
        if self
            .surface
            .as_ref()
            .is_some_and(|s| s.output.as_ref() != output)
        {
            self.hide();
        }
        let Some(shown) = self.surface.as_mut() else {
            self.surface = Some(self.create(output, position, pixmap, qh));
            return;
        };
        if shown.configured
            && shown.size == size
            && shown.picture.1 == position
            && shown.picture.0 == pixmap
        {
            return;
        }
        shown.picture = (pixmap, position);
        if shown.size != size {
            // The picture follows once the compositor has agreed
            shown.size = size;
            shown.configured = false;
            shown.layer.set_size(size.0, size.1);
            shown.surface.commit();
        }
        self.attach(qh);
    }

    fn create(
        &self,
        output: Option<&wl_output::WlOutput>,
        position: (i32, i32),
        pixmap: Pixmap,
        qh: &QueueHandle<State>,
    ) -> Surface {
        let size = (pixmap.width(), pixmap.height());
        let surface = self.compositor.create_surface(qh, ());
        // Clicks go to the application
        let region = self.compositor.create_region(qh, ());
        surface.set_input_region(Some(&region));
        region.destroy();
        let layer = self.shell.get_layer_surface(
            &surface,
            output,
            zwlr_layer_shell_v1::Layer::Overlay,
            self.name.into(),
            qh,
            (),
        );
        layer.set_anchor(zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left);
        // Positions count from the output's corner, not from below a bar
        layer.set_exclusive_zone(-1);
        layer.set_size(size.0, size.1);
        surface.commit();
        Surface {
            surface,
            layer,
            output: output.cloned(),
            size,
            configured: false,
            picture: (pixmap, position),
        }
    }

    /// The compositor accepted a size
    pub fn configure(
        &mut self,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        serial: u32,
        size: (u32, u32),
        qh: &QueueHandle<State>,
    ) {
        let Some(shown) = self.surface.as_mut().filter(|s| s.layer == *layer) else {
            return;
        };
        layer.ack_configure(serial);
        // Otherwise it answers an older size, and another answer follows
        if size == shown.size {
            shown.configured = true;
            self.attach(qh);
        }
    }

    /// The compositor closed it, such as when the output was unplugged
    pub fn closed(&mut self, layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1) {
        if self.surface.as_ref().is_some_and(|s| s.layer == *layer) {
            self.hide();
        }
    }

    fn attach(&self, qh: &QueueHandle<State>) {
        let Some(shown) = self.surface.as_ref().filter(|s| s.configured) else {
            return;
        };
        let (pixmap, (x, y)) = &shown.picture;
        let (width, height) = (pixmap.width() as i32, pixmap.height() as i32);
        let bytes = pixmap.data().len();
        let Some((pool, mut data)) = create_shm_pool(&self.shm, qh, bytes, self.name) else {
            return;
        };
        copy_pixmap_to_shm(pixmap, &mut data);
        // Destroyed when the compositor releases it
        let format = wl_shm::Format::Argb8888;
        let buffer = pool.create_buffer(0, width, height, width * 4, format, qh, ());
        pool.destroy();
        shown.layer.set_margin(*y, 0, 0, *x);
        shown.surface.attach(Some(&buffer), 0, 0);
        shown.surface.damage_buffer(0, 0, width, height);
        shown.surface.commit();
    }

    pub fn hide(&mut self) {
        if let Some(shown) = self.surface.take() {
            shown.layer.destroy();
            shown.surface.destroy();
        }
    }
}
