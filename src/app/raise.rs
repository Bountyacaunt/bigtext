//! Brings the window to the front on Wayland with the activation token of a later launch.
//!
//! Wayland lets a window come forward only with a token the desktop gave to what the user
//! clicked: a file manager passes it to the BigText it starts, which hands it over with the
//! file (see `instance`). winit cannot use such a token on a window that is already open, and
//! a minimized window draws no frames, so this is called from the thread that takes the files.

#[cfg(target_os = "linux")]
pub use wayland::Raiser;

/// The other systems raise the window in `BigTextApp::logic`.
#[cfg(not(target_os = "linux"))]
#[derive(Clone, Default)]
pub struct Raiser(());

#[cfg(not(target_os = "linux"))]
impl Raiser {
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        Self(())
    }
    pub fn raise(&self, _token: &str) {}
    pub fn close(&self) {}
}

#[cfg(target_os = "linux")]
mod wayland {
    use std::sync::{Arc, Mutex, PoisonError};

    use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
    use wayland_backend::client::{Backend, ObjectId};
    use wayland_client::globals::{registry_queue_init, GlobalListContents};
    use wayland_client::protocol::{wl_registry::WlRegistry, wl_surface::WlSurface};
    use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
    use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

    /// Does nothing on X11, without the desktop's support, and once closed.
    #[derive(Clone, Default)]
    pub struct Raiser(Arc<Mutex<Option<Target>>>);

    struct Target {
        connection: Connection,
        activation: XdgActivationV1,
        surface: WlSurface,
    }

    impl Raiser {
        pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
            Self(Arc::new(Mutex::new(target(cc))))
        }

        pub fn raise(&self, token: &str) {
            let target = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(t) = &*target {
                t.activation.activate(token.to_owned(), &t.surface);
                let _ = t.connection.flush();
            }
        }

        /// Lets go of the window; to be called before it is destroyed.
        pub fn close(&self) {
            self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        }
    }

    fn target(cc: &eframe::CreationContext<'_>) -> Option<Target> {
        let RawDisplayHandle::Wayland(display) = cc.display_handle().ok()?.as_raw() else {
            return None;
        };
        let RawWindowHandle::Wayland(window) = cc.window_handle().ok()?.as_raw() else {
            return None;
        };
        // SAFETY: winit's open connection, which outlives the window; `Raiser::close` drops
        // this use of it before the window goes.
        let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
        let connection = Connection::from_backend(backend);
        let (globals, queue) = registry_queue_init::<Ignore>(&connection).ok()?;
        let activation = globals.bind(&queue.handle(), 1..=1, ()).ok()?;
        // SAFETY: the window's live wl_surface, not used after `Raiser::close`.
        let id =
            unsafe { ObjectId::from_ptr(WlSurface::interface(), window.surface.as_ptr().cast()) }
                .ok()?;
        let surface = WlSurface::from_id(&connection, id).ok()?;
        Some(Target {
            connection,
            activation,
            surface,
        })
    }

    /// No event matters here.
    struct Ignore;

    impl Dispatch<WlRegistry, GlobalListContents> for Ignore {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: <WlRegistry as Proxy>::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<XdgActivationV1, ()> for Ignore {
        fn event(
            _: &mut Self,
            _: &XdgActivationV1,
            _: <XdgActivationV1 as Proxy>::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }
}
