use crate::protocol::client::VncClient;
use crate::protocol::text_input::TypedText;
use crate::sessions::SessionIdentity;
use crossbeam_channel::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

#[derive(Clone, Debug)]
pub struct ConnectionParams {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    /// The saved session selected by the user, independent of its endpoint.
    pub source_session: Option<SessionIdentity>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credentials {
    pub username: Option<String>,
    pub password: String,
}

/// A single changed rectangle: tightly-packed `w*h*4` RGBA bytes at (x, y).
pub struct FbRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

/// Messages sent from the VNC background thread to the UI thread.
pub enum VncEvent {
    DesktopSize(u32, u32),
    /// Only the rectangles that changed this update — applied as partial
    /// texture updates so we never re-upload the whole framebuffer.
    FramebufferRects(Vec<FbRect>),
    /// Optional timing metadata preceding this update's pixel snapshots.
    ProfileUpdate(crate::profiling::UpdateProfile),
    /// FIFO completion fence. Keep the non-cloneable credit until all preceding
    /// events in this update have been applied, not merely dequeued.
    UpdateComplete(tokio::sync::OwnedSemaphorePermit),
    DesktopName(String),
    /// Server sent clipboard text.
    ClipboardText(String),
    /// Nonfatal feedback for a user-requested clipboard operation.
    ClipboardStatus {
        message: String,
        is_error: bool,
    },
    /// Server requires VNC authentication — UI should prompt for password.
    NeedPassword,
    /// Ask only for missing fields after the server selects its auth subtype.
    NeedCredentials {
        username: Option<String>,
        needs_username: bool,
        needs_password: bool,
    },
    Error(String),
    Disconnected,
}

/// Commands sent from the UI thread to the VNC background thread.
pub enum VncCommand {
    KeyEvent {
        down: bool,
        keysym: u32,
    },
    PointerEvent {
        buttons: u8,
        x: u16,
        y: u16,
    },
    /// Send clipboard text to the server.
    SetClipboard(QueuedClipboard),
    /// One pending hover sample; newer adjacent hover samples replace it.
    PointerMotion(QueuedMotion),
    /// Type prevalidated text using ordinary RFB key taps, without clipboard
    /// protocol support on the server.
    TypeText(TypedText),
    /// Response to NeedPassword: provide the password to the waiting auth step.
    ProvidePassword(String),
    ProvideCredentials(Credentials),
    Disconnect,
}

pub struct QueuedClipboard {
    pub(crate) text: String,
    pub(crate) _permit: OwnedSemaphorePermit,
}

impl QueuedClipboard {
    #[cfg(test)]
    pub(crate) fn fixture(text: String) -> Self {
        Self {
            text,
            _permit: Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Pointer {
    buttons: u8,
    x: u16,
    y: u16,
}

#[derive(Clone)]
pub struct QueuedMotion(Arc<Mutex<Option<Pointer>>>);

impl QueuedMotion {
    pub(crate) fn take(self) -> Option<(u8, u16, u16)> {
        self.0.lock().unwrap().take().map(|p| (p.buttons, p.x, p.y))
    }

    fn replace(&self, next: Pointer) -> bool {
        let mut pending = self.0.lock().unwrap();
        if pending.is_none() {
            return false;
        }
        *pending = Some(next);
        true
    }
}

const COMMAND_CAPACITY: usize = 64;
const TRANSITION_RESERVE: usize = 8;
const COMMAND_BUSY: &str = "VNC connection input queue is full";
const CONNECTION_GONE: &str = "VNC connection is no longer available";

#[derive(Clone, Copy)]
enum CloseReason {
    User,
    QueueOverflow,
}

#[derive(Default)]
struct InputGate {
    reason: Option<CloseReason>,
    buttons: u8,
    pointer: Option<Pointer>,
    hover_tail: Option<QueuedMotion>,
}

#[derive(Default)]
struct Shutdown {
    gate: Mutex<InputGate>,
    notify: Notify,
}

pub struct VncConnection {
    pub event_rx: Receiver<VncEvent>,
    cmd_tx: Sender<VncCommand>,
    shutdown: Arc<Shutdown>,
    clipboard_offer: Arc<Semaphore>,
}

impl Drop for VncConnection {
    fn drop(&mut self) {
        // Queued or already-drained fences may outlive their connection. Never
        // wait for those credits to stop the worker when its consumer is gone.
        self.disconnect();
    }
}

impl VncConnection {
    pub fn connect(params: ConnectionParams) -> Self {
        let (event_tx, event_rx) = crossbeam_channel::unbounded::<VncEvent>();
        let (cmd_tx, cmd_rx) = crossbeam_channel::bounded::<VncCommand>(COMMAND_CAPACITY + 1);
        let shutdown = Arc::new(Shutdown::default());
        let worker_shutdown = shutdown.clone();

        thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");

            rt.block_on(async {
                // Cancel the whole session, rather than retrying a partially
                // read protocol message. This also closes the race where owner
                // drop releases a credit just as the decoder enters a read.
                let result = tokio::select! {
                    biased;
                    _ = worker_shutdown.notify.notified() => Ok(()),
                    result = VncClient::connect(&params, event_tx.clone(), cmd_rx) => result,
                };
                let reason = worker_shutdown.gate.lock().unwrap().reason;
                let event = match (reason, result) {
                    (Some(CloseReason::QueueOverflow), _) => VncEvent::Error(
                        "VNC input stalled; disconnected to avoid losing key or button state"
                            .into(),
                    ),
                    (Some(CloseReason::User), _) | (None, Ok(())) => VncEvent::Disconnected,
                    (None, Err(error)) => VncEvent::Error(error.to_string()),
                };
                let _ = event_tx.send(event);
            });
        });

        Self {
            event_rx,
            cmd_tx,
            shutdown,
            clipboard_offer: Arc::new(Semaphore::new(1)),
        }
    }

    #[cfg(test)]
    pub fn from_channels(event_rx: Receiver<VncEvent>, cmd_tx: Sender<VncCommand>) -> Self {
        Self {
            event_rx,
            cmd_tx,
            shutdown: Arc::new(Shutdown::default()),
            clipboard_offer: Arc::new(Semaphore::new(1)),
        }
    }

    #[cfg(test)]
    pub(crate) fn command_observer(&self) -> Sender<VncCommand> {
        self.cmd_tx.clone()
    }

    fn admit(
        &self,
        gate: &mut InputGate,
        command: VncCommand,
        required: bool,
    ) -> Result<(), String> {
        if gate.reason.is_some() {
            return Err(CONNECTION_GONE.into());
        }
        let capacity = if required {
            COMMAND_CAPACITY
        } else {
            COMMAND_CAPACITY - TRANSITION_RESERVE
        };
        if self.cmd_tx.len() >= capacity {
            if required {
                self.stop(gate, CloseReason::QueueOverflow);
            }
            return Err(COMMAND_BUSY.into());
        }
        self.cmd_tx
            .try_send(command)
            .map_err(|_| CONNECTION_GONE.into())
    }

    fn queue_barrier(&self, command: VncCommand, required: bool) -> Result<(), String> {
        let mut gate = self.shutdown.gate.lock().unwrap();
        self.admit(&mut gate, command, required)?;
        // Do not replace a scheduled mouse position across an ordered command.
        gate.hover_tail = None;
        gate.pointer = None;
        Ok(())
    }

    pub fn send_key(&self, down: bool, keysym: u32) {
        let _ = self.queue_barrier(VncCommand::KeyEvent { down, keysym }, true);
    }

    pub fn send_pointer(&self, buttons: u8, x: u16, y: u16) {
        let mut gate = self.shutdown.gate.lock().unwrap();
        let pointer = Pointer { buttons, x, y };
        if gate.reason.is_some() || gate.pointer == Some(pointer) {
            return;
        }
        // Preserve full-coordinate button/wheel transitions and drag strokes.
        // Only adjacent hover with all buttons up is eligible for coalescing.
        if gate.buttons != buttons || buttons != 0 {
            if self
                .admit(&mut gate, VncCommand::PointerEvent { buttons, x, y }, true)
                .is_ok()
            {
                gate.buttons = buttons;
                gate.pointer = Some(pointer);
                gate.hover_tail = None;
            }
        } else {
            let replaced = gate
                .hover_tail
                .as_ref()
                .is_some_and(|tail| tail.replace(pointer));
            if !replaced {
                let tail = QueuedMotion(Arc::new(Mutex::new(Some(pointer))));
                if self
                    .admit(&mut gate, VncCommand::PointerMotion(tail.clone()), false)
                    .is_err()
                {
                    // Hover is best-effort under overload. A subsequent button
                    // message still contains its own position and cannot be dropped.
                    return;
                }
                gate.hover_tail = Some(tail);
            }
            gate.pointer = Some(pointer);
        }
    }

    pub fn send_clipboard(&self, text: String) -> Result<(), String> {
        if text.len() >= crate::protocol::clipboard::MAX_TEXT_BYTES {
            return Err("Local clipboard exceeds 8 MiB limit".into());
        }
        let permit = self
            .clipboard_offer
            .clone()
            .try_acquire_owned()
            .map_err(|_| "A VNC clipboard offer is already pending".to_string())?;
        self.queue_barrier(
            VncCommand::SetClipboard(QueuedClipboard {
                text,
                _permit: permit,
            }),
            false,
        )
    }

    pub fn type_text(&self, text: TypedText) -> Result<(), String> {
        self.queue_barrier(VncCommand::TypeText(text), false)
    }

    pub fn provide_credentials(&self, credentials: Credentials) {
        let _ = self.queue_barrier(VncCommand::ProvideCredentials(credentials), true);
    }

    pub fn disconnect(&self) {
        self.stop(&mut self.shutdown.gate.lock().unwrap(), CloseReason::User);
    }

    fn stop(&self, gate: &mut InputGate, why: CloseReason) {
        if gate.reason.is_none() {
            gate.reason = Some(why);
            // Synchronous credential waits consume the reserved queue slot.
            // In-session I/O can be cancelled even with a stuck writer/socket.
            let _ = self.cmd_tx.try_send(VncCommand::Disconnect);
            self.shutdown.notify.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnected_clipboard_actions_report_errors_without_payloads() {
        let (_event_tx, event_rx) = crossbeam_channel::unbounded();
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        drop(cmd_rx);
        let connection = VncConnection::from_channels(event_rx, cmd_tx);
        let message = "private clipboard value";
        let expected = "VNC connection is no longer available";
        assert_eq!(
            connection.send_clipboard(message.into()).unwrap_err(),
            expected
        );
        assert_eq!(
            connection
                .type_text(TypedText::new(message).unwrap())
                .unwrap_err(),
            expected
        );
    }
    #[test]
    fn paused_writer_coalesces_only_adjacent_hover_and_keeps_transitions_in_order() {
        let (_event_tx, event_rx) = crossbeam_channel::unbounded();
        let (cmd_tx, cmd_rx) = crossbeam_channel::bounded(COMMAND_CAPACITY + 1);
        let connection = VncConnection::from_channels(event_rx, cmd_tx);

        // No reader is polling. Repaints at a stationary pointer and a burst
        // of real adjacent hover movements still occupy one queue slot.
        for _ in 0..COMMAND_CAPACITY * 3 {
            connection.send_pointer(0, 1, 2);
        }
        assert_eq!(cmd_rx.len(), 1);
        for x in 2..80 {
            connection.send_pointer(0, x, 2);
        }
        assert_eq!(cmd_rx.len(), 1);

        connection.send_key(true, 65);
        connection.send_pointer(0, 80, 2);
        connection.send_pointer(0, 81, 2);
        connection.send_pointer(1, 82, 2);
        connection.send_pointer(1, 83, 2);
        connection.send_pointer(0, 83, 2);
        connection.send_pointer(8, 83, 2);
        connection.send_pointer(0, 83, 2);
        connection.send_key(false, 65);
        assert!(connection.shutdown.gate.lock().unwrap().reason.is_none());

        let mut wire_order = Vec::new();
        while let Ok(command) = cmd_rx.try_recv() {
            wire_order.push(match command {
                VncCommand::PointerMotion(motion) => motion.take().unwrap(),
                VncCommand::PointerEvent { buttons, x, y } => (buttons, x, y),
                VncCommand::KeyEvent { down, keysym } => (100 + u8::from(down), keysym as u16, 0),
                _ => panic!("unexpected command"),
            });
        }
        assert_eq!(
            wire_order,
            [
                (0, 79, 2),
                (101, 65, 0),
                (0, 81, 2),
                (1, 82, 2),
                (1, 83, 2),
                (0, 83, 2),
                (8, 83, 2),
                (0, 83, 2),
                (100, 65, 0)
            ]
        );
        for _ in 0..COMMAND_CAPACITY * 3 {
            connection.send_pointer(0, 83, 2);
        }
        // One snapshot after the key barrier, not a constant flood.
        assert_eq!(cmd_rx.len(), 1);
    }

    #[test]
    fn clipboard_offer_releases_budget_after_writer_finishes_or_cancellation_drops_it() {
        let (_event_tx, event_rx) = crossbeam_channel::unbounded();
        let (cmd_tx, cmd_rx) = crossbeam_channel::bounded(COMMAND_CAPACITY + 1);
        let connection = VncConnection::from_channels(event_rx, cmd_tx);
        connection.send_clipboard("first".into()).unwrap();
        assert!(connection.send_clipboard("pending".into()).is_err());
        let in_flight = cmd_rx.try_recv().unwrap();
        assert!(connection.send_clipboard("still writing".into()).is_err());
        drop(in_flight);
        connection.send_clipboard("resumed".into()).unwrap();
        assert!(matches!(
            cmd_rx.try_recv().unwrap(),
            VncCommand::SetClipboard(_)
        ));
    }

    #[test]
    fn reserve_accepts_release_at_optional_capacity_and_cancel_at_total_capacity() {
        let (_event_tx, event_rx) = crossbeam_channel::unbounded();
        let (cmd_tx, cmd_rx) = crossbeam_channel::bounded(COMMAND_CAPACITY + 1);
        let connection = VncConnection::from_channels(event_rx, cmd_tx);
        // Fill without servicing input, as with a stalled peer.
        for _ in 0..COMMAND_CAPACITY - TRANSITION_RESERVE - 1 {
            connection.type_text(TypedText::new("x").unwrap()).unwrap();
        }
        connection.send_pointer(1, 5, 7);
        assert_eq!(
            connection
                .type_text(TypedText::new("x").unwrap())
                .unwrap_err(),
            COMMAND_BUSY
        );
        connection.send_pointer(0, 5, 7);
        for index in 1..TRANSITION_RESERVE {
            connection.send_key(index % 2 == 0, 65);
        }
        assert_eq!(cmd_rx.len(), COMMAND_CAPACITY);
        connection.send_key(false, 65);
        assert!(matches!(
            connection.shutdown.gate.lock().unwrap().reason,
            Some(CloseReason::QueueOverflow)
        ));
        assert_eq!(cmd_rx.len(), COMMAND_CAPACITY + 1);
        for _ in 0..COMMAND_CAPACITY - TRANSITION_RESERVE - 1 {
            assert!(matches!(
                cmd_rx.try_recv().unwrap(),
                VncCommand::TypeText(_)
            ));
        }
        assert!(matches!(
            cmd_rx.try_recv().unwrap(),
            VncCommand::PointerEvent {
                buttons: 1,
                x: 5,
                y: 7
            }
        ));
        assert!(matches!(
            cmd_rx.try_recv().unwrap(),
            VncCommand::PointerEvent {
                buttons: 0,
                x: 5,
                y: 7
            }
        ));
        for _ in 1..TRANSITION_RESERVE {
            assert!(matches!(
                cmd_rx.try_recv().unwrap(),
                VncCommand::KeyEvent { .. }
            ));
        }
        assert!(matches!(cmd_rx.try_recv().unwrap(), VncCommand::Disconnect));
        assert!(cmd_rx.is_empty());
    }
}
