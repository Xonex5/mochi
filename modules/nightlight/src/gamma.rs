//! The screens' gamma through `wlr-gamma-control-unstable-v1`, on a Wayland
//! connection of the module's own: a gamma control for every output while
//! the light is warm or the output has a [`Level`] of its own, set from
//! [`crate::color::ramps`], and none otherwise. Destroying a control gives
//! the output its own gamma back, so the screens return to normal when
//! Mochi stops, even if it crashes.
//!
//! Night light is the only client in Mochi that asks for gamma: the gamma
//! plugin's levels come here with `screen`. On Hyprland a refused request
//! stays registered against the output and blocks it for every client
//! until the compositor restarts, so two clients must never ask for the
//! same output.
//!
//! Outputs plugged in later get the same temperature. Virtual outputs,
//! like the share module's, have no gamma and are left out. A compositor
//! gives one client each output's gamma: with another night light running,
//! like wlsunset, the controls fail and the module says so. A screen that
//! has no gamma of its own is skipped, and the others stay warm.
//!
//! Like the clipboard's, it runs as a tokio task that waits for the socket
//! or for a new temperature.

use std::collections::HashMap;
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, RawFd};

use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;
use wayland_client::backend::WaylandError;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols_wlr::gamma_control::v1::client::{
    zwlr_gamma_control_manager_v1::ZwlrGammaControlManagerV1,
    zwlr_gamma_control_v1::{self, ZwlrGammaControlV1},
};

use crate::color::{self, Level};

#[derive(Debug)]
enum Request {
    /// The temperature: `None` for daylight.
    Kelvin(Option<u32>),
    /// One output's own level, by its connector name.
    Level(String, Level),
}

/// What the Wayland side tells the module.
#[derive(Debug)]
pub enum Note {
    /// Night light's problem, to show.
    Problem(String),
    /// The screens whose gamma the compositor refused, by connector name,
    /// each time that changes.
    Refused(Vec<String>),
}

#[derive(Debug)]
pub struct Gamma {
    requests: mpsc::UnboundedSender<Request>,
}

impl Gamma {
    /// Sets the temperature: `None` gives the screens their own gamma back,
    /// except for the levels.
    pub fn set(&self, kelvin: Option<u32>) -> Result<(), String> {
        self.send(Request::Kelvin(kelvin))
    }

    /// Sets an output's own luminosity and gamma, on top of the warmth.
    pub fn level(&self, output: String, level: Level) -> Result<(), String> {
        self.send(Request::Level(output, level))
    }

    fn send(&self, request: Request) -> Result<(), String> {
        self.requests
            .send(request)
            .map_err(|_| "lost the night light's Wayland connection".to_owned())
    }
}

/// Connects, and tells `notes` when an output's gamma can't be set.
pub fn start(notes: mpsc::UnboundedSender<Note>) -> Result<Gamma, String> {
    let connection = Connection::connect_to_env()
        .map_err(|error| format!("cannot connect to the Wayland display: {error}"))?;
    let (globals, queue) = registry_queue_init::<Client>(&connection)
        .map_err(|error| format!("cannot read the Wayland globals: {error}"))?;
    let handle = queue.handle();
    let manager: ZwlrGammaControlManagerV1 = globals
        .bind(&handle, 1..=1, ())
        .map_err(|_| "the compositor doesn't support wlr-gamma-control-unstable-v1".to_owned())?;
    let mut client = Client {
        manager,
        outputs: HashMap::new(),
        kelvin: None,
        levels: HashMap::new(),
        notes,
        lost: false,
        refused: Vec::new(),
    };
    globals.contents().with_list(|list| {
        for global in list {
            if global.interface == wl_output::WlOutput::interface().name {
                client.add_output(globals.registry(), global.name, global.version, &handle);
            }
        }
    });
    let (requests, receiver) = mpsc::unbounded_channel();
    tokio::spawn(run(connection, queue, client, receiver));
    Ok(Gamma { requests })
}

async fn run(
    connection: Connection,
    mut queue: EventQueue<Client>,
    mut client: Client,
    mut requests: mpsc::UnboundedReceiver<Request>,
) {
    let socket = match AsyncFd::new(Socket(connection.backend().poll_fd().as_raw_fd())) {
        Ok(socket) => socket,
        Err(error) => {
            tracing::error!(%error, "cannot watch the Wayland socket");
            return;
        }
    };
    let handle = queue.handle();
    loop {
        if let Err(error) = queue.dispatch_pending(&mut client) {
            tracing::error!(%error, "lost the night light's Wayland connection");
            return;
        }
        client.note_refused();
        if let Err(error) = queue.flush() {
            tracing::error!(%error, "lost the night light's Wayland connection");
            return;
        }
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        tokio::select! {
            ready = socket.readable() => {
                let Ok(mut ready) = ready else { return };
                match guard.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => {}
                    Err(error) => {
                        tracing::error!(%error, "lost the night light's Wayland connection");
                        let _ = client.notes.send(Note::Problem(error.to_string()));
                        return;
                    }
                }
                ready.clear_ready();
            }
            request = requests.recv() => {
                drop(guard);
                match request {
                    Some(Request::Kelvin(kelvin)) => {
                        client.kelvin = kelvin;
                        client.lost = false;
                        // Another night light may have let go since.
                        for output in client.outputs.values_mut() {
                            output.refused = false;
                        }
                        client.apply_all(&handle);
                    }
                    // A slider sends many: a refused output isn't asked
                    // again for each.
                    Some(Request::Level(name, level)) => {
                        if level.adjusted() {
                            client.levels.insert(name.clone(), level);
                        } else {
                            client.levels.remove(&name);
                        }
                        let daylight = !client
                            .kelvin
                            .is_some_and(|kelvin| kelvin < color::NEUTRAL);
                        let mut globals = Vec::new();
                        for (global, output) in &mut client.outputs {
                            if output.name.as_deref() == Some(&name) {
                                // Back to normal at daylight, it asks for
                                // nothing, so nothing is refused.
                                if daylight && !level.adjusted() {
                                    output.refused = false;
                                }
                                globals.push(*global);
                            }
                        }
                        for global in globals {
                            client.apply(global, &handle);
                        }
                    }
                    // Dropping the controls with the connection restores
                    // the screens.
                    None => return,
                }
            }
        }
    }
}

/// The connection's file descriptor, for tokio to watch.
struct Socket(RawFd);

impl AsRawFd for Socket {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

struct Output {
    output: wl_output::WlOutput,
    control: Option<ZwlrGammaControlV1>,
    /// Steps per channel, once the compositor says.
    size: Option<usize>,
    /// Its connector name, like DP-3, once the compositor says.
    name: Option<String>,
    /// The compositor described it, so its name is known when it has one.
    ready: bool,
    /// The compositor refused its gamma since the last request.
    refused: bool,
}

impl Output {
    /// A virtual output, like the share module's, has no gamma to set.
    fn is_virtual(&self) -> bool {
        self.name
            .as_deref()
            .is_some_and(mochi_core::compositor::is_virtual)
    }
}

struct Client {
    manager: ZwlrGammaControlManagerV1,
    /// By the output's global name.
    outputs: HashMap<u32, Output>,
    kelvin: Option<u32>,
    /// Outputs' own levels, by connector name.
    levels: HashMap<String, Level>,
    notes: mpsc::UnboundedSender<Note>,
    /// A control failed since the last request: said once, not per output.
    lost: bool,
    /// The refused screens last said.
    refused: Vec<String>,
}

impl Client {
    /// Says which screens the compositor refused, when that changed.
    fn note_refused(&mut self) {
        let mut refused: Vec<String> = self
            .outputs
            .values()
            .filter(|output| output.refused && output.ready && !output.is_virtual())
            .filter_map(|output| output.name.clone())
            .collect();
        refused.sort();
        if refused != self.refused {
            self.refused = refused.clone();
            let _ = self.notes.send(Note::Refused(refused));
        }
    }

    fn add_output(
        &mut self,
        registry: &wl_registry::WlRegistry,
        name: u32,
        version: u32,
        handle: &QueueHandle<Self>,
    ) {
        let output = registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), handle, name);
        // Before version 2 no `done` comes to wait for.
        let ready = output.version() < 2;
        self.outputs.insert(
            name,
            Output {
                output,
                control: None,
                size: None,
                name: None,
                ready,
                refused: false,
            },
        );
        if ready {
            self.apply(name, handle);
        }
    }

    fn apply_all(&mut self, handle: &QueueHandle<Self>) {
        let names: Vec<u32> = self.outputs.keys().copied().collect();
        for name in names {
            self.apply(name, handle);
        }
    }

    /// Brings one output to the temperature and its level: a control and
    /// its table when warm or adjusted, no control otherwise.
    fn apply(&mut self, name: u32, handle: &QueueHandle<Self>) {
        let Some(output) = self.outputs.get_mut(&name) else {
            return;
        };
        if !output.ready || output.is_virtual() || output.refused {
            return;
        }
        let level = output
            .name
            .as_ref()
            .and_then(|screen| self.levels.get(screen))
            .copied()
            .unwrap_or(Level::NORMAL);
        let warm = self.kelvin.filter(|kelvin| *kelvin < color::NEUTRAL);
        if warm.is_none() && !level.adjusted() {
            if let Some(control) = output.control.take() {
                control.destroy();
            }
            output.size = None;
            return;
        }
        let kelvin = warm.unwrap_or(color::NEUTRAL);
        let Some(control) = &output.control else {
            // The size comes back as an event, which applies the table.
            output.control = Some(self.manager.get_gamma_control(&output.output, handle, name));
            return;
        };
        let Some(size) = output.size else {
            return;
        };
        if let Err(error) = set_table(control, size, kelvin, level) {
            tracing::warn!(%error, "cannot set an output's gamma");
        }
    }
}

/// Hands the compositor the table in a memfd.
fn set_table(
    control: &ZwlrGammaControlV1,
    size: usize,
    kelvin: u32,
    level: Level,
) -> std::io::Result<()> {
    let table = color::ramps(size, kelvin, level);
    let bytes: Vec<u8> = table.iter().flat_map(|step| step.to_ne_bytes()).collect();
    // SAFETY: the name is a valid C string, and memfd_create returns a new
    // descriptor or -1.
    let fd = unsafe { libc::memfd_create(c"mochi-gamma".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: memfd_create returned a new descriptor nobody else owns.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    file.write_all(&bytes)?;
    // Compositors read from where the file is.
    file.seek(SeekFrom::Start(0))?;
    control.set_gamma(file.as_fd());
    Ok(())
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Client {
    fn event(
        client: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == wl_output::WlOutput::interface().name => {
                client.add_output(registry, name, version, handle);
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(output) = client.outputs.remove(&name) {
                    if let Some(control) = output.control {
                        control.destroy();
                    }
                    if output.output.version() >= 3 {
                        output.output.release();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for Client {
    fn event(
        client: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        let Some(output) = client.outputs.get_mut(global) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => output.name = Some(name),
            // Described: its name is known, so a virtual one stays out.
            wl_output::Event::Done if !output.ready => {
                output.ready = true;
                client.apply(*global, handle);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrGammaControlManagerV1, ()> for Client {
    fn event(
        _: &mut Self,
        _: &ZwlrGammaControlManagerV1,
        _: <ZwlrGammaControlManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrGammaControlV1, u32> for Client {
    fn event(
        client: &mut Self,
        control: &ZwlrGammaControlV1,
        event: zwlr_gamma_control_v1::Event,
        name: &u32,
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        let Some(output) = client.outputs.get_mut(name) else {
            return;
        };
        // An answer to a control since replaced.
        if output.control.as_ref() != Some(control) {
            return;
        }
        match event {
            zwlr_gamma_control_v1::Event::GammaSize { size } => {
                output.size = Some(size as usize);
                client.apply(*name, handle);
            }
            zwlr_gamma_control_v1::Event::Failed => {
                control.destroy();
                output.control = None;
                output.size = None;
                output.refused = true;
                let screen = output.name.clone().unwrap_or_else(|| "a screen".to_owned());
                // Only a problem when no screen is left to warm.
                let others = client
                    .outputs
                    .values()
                    .any(|output| output.ready && !output.is_virtual() && !output.refused);
                if others {
                    tracing::warn!(
                        screen,
                        "the compositor has no gamma for this screen; night light warms the others"
                    );
                } else if !client.lost {
                    client.lost = true;
                    let _ = client.notes.send(Note::Problem(
                        "the compositor refused the screens' gamma: another night light, like wlsunset or hyprsunset, may hold it".to_owned(),
                    ));
                }
            }
            _ => {}
        }
    }
}
