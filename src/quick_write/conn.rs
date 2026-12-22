//! The Wayland connection of the clipboard thread: the parts of
//! wlroots-bridge's `conn.rs` that its `clipboard.rs` (copied here) uses.

use anyhow::{Context, Result, anyhow};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle};

#[derive(Debug, Clone, Copy)]
pub struct BoundGlobal {
    pub name: u32,
    pub version: u32,
}

#[derive(Debug, Default)]
pub struct Globals {
    pub seat: Option<BoundGlobal>,
    /// `ext_data_control_manager_v1`.
    pub ext_data_control: Option<BoundGlobal>,
    /// `zwlr_data_control_manager_v1`: the same on older compositors.
    pub wlr_data_control: Option<BoundGlobal>,
}

pub struct Conn {
    pub conn: Connection,
    registry: wl_registry::WlRegistry,
    pub globals: Globals,
}

#[derive(Default)]
struct RegistryState {
    globals: Globals,
}

impl Conn {
    pub fn connect() -> Result<Self> {
        let conn = Connection::connect_to_env()
            .context("failed to connect to the Wayland compositor (is WAYLAND_DISPLAY set?)")?;
        let mut queue = conn.new_event_queue::<RegistryState>();
        let registry = conn.display().get_registry(&queue.handle(), ());
        let mut state = RegistryState::default();
        queue
            .roundtrip(&mut state)
            .context("failed the initial registry roundtrip")?;
        Ok(Self {
            conn,
            registry,
            globals: state.globals,
        })
    }

    pub fn bind<I, U, D>(&self, global: BoundGlobal, cap: u32, qh: &QueueHandle<D>, udata: U) -> I
    where
        I: wayland_client::Proxy + 'static,
        D: Dispatch<I, U> + 'static,
        U: Send + Sync + 'static,
    {
        let version = global.version.min(cap);
        self.registry
            .bind::<I, U, D>(global.name, version, qh, udata)
    }

    pub fn bind_seat<D>(&self, qh: &QueueHandle<D>) -> Result<wl_seat::WlSeat>
    where
        D: Dispatch<wl_seat::WlSeat, ()> + 'static,
    {
        let g = self
            .globals
            .seat
            .ok_or_else(|| anyhow!("compositor does not advertise wl_seat"))?;
        Ok(self.bind(g, 7, qh, ()))
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for RegistryState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            let bound = Some(BoundGlobal { name, version });
            match interface.as_str() {
                "wl_seat" => state.globals.seat = bound,
                "ext_data_control_manager_v1" => state.globals.ext_data_control = bound,
                "zwlr_data_control_manager_v1" => state.globals.wlr_data_control = bound,
                _ => {}
            }
        }
    }
}
