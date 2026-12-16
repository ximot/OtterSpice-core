//! One SPICE session on an Incus VGA console, as the app sees it: [`Session`] takes input and
//! commands, [`SessionDelegate`] gets the picture, cursor, sound, clipboard and state.
//!
//! Threading: everything runs on the library's runtime ([`crate::ffi::RT`]). Each SPICE
//! channel is one task that owns its state and its stream; the `Session` methods only post to
//! those tasks and never block. A supervisor task ends the session when `close()` is called
//! (or the `Session` is dropped), the main channel fails or the console's control websocket
//! closes. Other channels may fail or be missing without ending it ([`ChannelState`]). A
//! malformed message on any channel is logged and dropped.
//!
//! Delegate callbacks come from the runtime's worker threads, never the app's main thread.
//! Each kind comes from one channel task, so e.g. `on_frame` is never called concurrently
//! with itself, but `on_frame` and `on_audio` may run at the same time. Callbacks must return
//! quickly (copy and hand over to the main queue; never wait on the main thread
//! synchronously). `on_closed` is the last call, made once.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, oneshot},
    task::{JoinHandle, JoinSet},
    time::{MissedTickBehavior, interval, timeout},
};

use crate::{
    agent::AgentEvent,
    channels::{
        MAIN_CAPS, caps_for,
        common::{self, AckState, Outgoing},
        cursor::{CursorImage, CursorState, handle_cursor},
        display::{ImageCaches, display_start, handle_display},
        inputs::{
            InputsState, MODIFIER_CAPS_LOCK, MODIFIER_NUM_LOCK, MODIFIER_SCROLL_LOCK, MouseButton,
            handle_inputs, key_down, key_up,
        },
        main::{MainState, handle_main},
        playback::{self, PlaybackState, handle_playback},
    },
    ffi::{AudioEvent, ChannelState, CoreError, RemoteConfig, SessionOptions, on_rt},
    incus::{ConsoleOp, Vm, open_console},
    keymap::{KeymapOptions, mac_keycode_to_scancode_with},
    proto::{SpiceError, consts::*, link, read_msg, write_msg},
    surface::Surface,
    transport::SpiceStream,
};

const LINK_TIMEOUT: Duration = Duration::from_secs(10);
/// `on_frame` at most 60 times a second.
const FRAME_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 60);
/// Wheel notches sent for one `scroll` call at most.
const MAX_SCROLL_NOTCHES: u32 = 10;

/// Implemented by the app. See the module docs for threading.
///
/// The session holds the delegate until `on_closed`, then lets it go; no callback comes after
/// that. The `Session` does not hold the delegate, so a delegate may keep its `Session`, but it
/// should drop it in `on_closed` (and a session the app wants gone must be `close()`d, as the
/// running session keeps the delegate, and with it the `Session`, alive).
#[uniffi::export(with_foreign)]
pub trait SessionDelegate: Send + Sync {
    /// The whole primary surface, BGRA top-down (`premultipliedFirst | byteOrder32Little`),
    /// after something was drawn; at most 60 per second, none while hidden (`set_visible`).
    fn on_frame(&self, width: u32, height: u32, stride: u32, bgra: Vec<u8>);
    /// New cursor shape or visibility. A 0x0 shape with `visible` means: show the default
    /// cursor (a shape this client does not decode).
    fn on_cursor(
        &self,
        width: u32,
        height: u32,
        hot_x: u32,
        hot_y: u32,
        bgra: Vec<u8>,
        visible: bool,
    );
    /// The guest copied text.
    fn on_clipboard_text(&self, text: String);
    /// Guest sound; while hidden only `Start`/`Stop` come (no samples).
    fn on_audio(&self, event: AudioEvent);
    /// The guest agent is ready (clipboard, resize work) or went away.
    fn on_agent(&self, connected: bool);
    /// Which channels are up: once after linking, then on every change.
    fn on_channels(&self, channels: ChannelState);
    /// The session ended: `None` after `close()`, otherwise why. The last call.
    fn on_closed(&self, error: Option<String>);
}

/// Switches the `Session` methods flip and the channel tasks read.
#[derive(Default)]
struct Flags {
    visible: AtomicBool,
    /// Send the next frame even without a change (shown again, new surface size).
    force_frame: AtomicBool,
    /// The inputs channel is up: input before that (or after it failed) is dropped.
    inputs_up: AtomicBool,
    /// Input commands sent and not yet handled by the inputs task.
    queued: AtomicUsize,
    /// Latest pointer position not yet taken by the inputs task (moves are coalesced).
    pending_move: Mutex<Option<(u32, u32)>>,
}

impl Flags {
    fn take_move(&self) -> Option<(u32, u32)> {
        self.pending_move
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

/// What every channel task can reach. Only the tasks hold it (not `Session`), so the
/// delegate goes away with the last task, after `on_closed`.
struct Shared {
    delegate: Arc<dyn SessionDelegate>,
    flags: Arc<Flags>,
}

fn set_up(c: &mut ChannelState, ty: u8, up: bool) {
    match ty {
        SPICE_CHANNEL_DISPLAY => c.display = up,
        SPICE_CHANNEL_INPUTS => c.inputs = up,
        SPICE_CHANNEL_CURSOR => c.cursor = up,
        SPICE_CHANNEL_PLAYBACK => c.playback = up,
        _ => {}
    }
}

/// Session id and `(type, id)` of every channel, from the main channel.
type ChannelList = (u32, Vec<(u8, u8)>);

enum MainCmd {
    Clipboard(String),
    Resize(u32, u32),
}

/// Queued input commands beyond which presses (key/button down, wheel) are dropped. Releases,
/// the Caps Lock sync and moves are never dropped, so nothing stays stuck down in the guest;
/// moves are coalesced, so they cannot pile up.
const INPUT_QUEUE: usize = 256;

enum InputCmd {
    Key(u16, bool),
    /// Send the latest position from `Flags::pending_move`, if still there.
    Move,
    /// A position held back for a press or release that follows it.
    MoveTo(u32, u32),
    Button(u8, bool),
    Scroll(i32),
    ReleaseAll,
    SyncModifiers(bool),
}

#[derive(uniffi::Object)]
pub struct Session {
    main: mpsc::UnboundedSender<MainCmd>,
    inputs: mpsc::UnboundedSender<InputCmd>,
    flags: Arc<Flags>,
    close: Mutex<Option<oneshot::Sender<()>>>,
}

impl Session {
    /// Queues input for the inputs channel. Without it (not linked yet, or failed) input is
    /// dropped: stale keys and moves replayed later would be worse than lost ones. The Caps
    /// Lock sync is kept for when the channel comes up. See [`INPUT_QUEUE`] for a full queue.
    fn input(&self, cmd: InputCmd) {
        let f = &self.flags;
        if !f.inputs_up.load(Ordering::SeqCst) && !matches!(cmd, InputCmd::SyncModifiers(_)) {
            return;
        }
        // a position still pending goes first, so a click lands where the pointer was
        if let Some((x, y)) = f.take_move() {
            self.send_input(InputCmd::MoveTo(x, y));
        }
        let press = matches!(
            cmd,
            InputCmd::Key(_, true) | InputCmd::Button(_, true) | InputCmd::Scroll(_)
        );
        if press && f.queued.load(Ordering::SeqCst) >= INPUT_QUEUE {
            return;
        }
        self.send_input(cmd);
    }

    fn send_input(&self, cmd: InputCmd) {
        // counted before sending: the task may handle it (and count it down) at once
        self.flags.queued.fetch_add(1, Ordering::SeqCst);
        if self.inputs.send(cmd).is_err() {
            self.flags.queued.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

#[uniffi::export]
impl Session {
    /// Opens the VM's VGA console and links the main channel; the other channels follow in the
    /// background (`on_channels`). `force` takes the console over from another viewer (ask
    /// the user first after `ConsoleBusy`).
    #[uniffi::constructor]
    pub async fn connect(
        remote: RemoteConfig,
        project: String,
        vm: String,
        force: bool,
        options: SessionOptions,
        delegate: Arc<dyn SessionDelegate>,
    ) -> Result<Arc<Session>, CoreError> {
        on_rt(start(remote, project, vm, force, options, delegate)).await?
    }

    /// A macOS virtual keycode (`kVK_*`) went down or up. Keys with no PC equivalent are ignored.
    pub fn key(&self, mac_keycode: u16, down: bool) {
        self.input(InputCmd::Key(mac_keycode, down));
    }

    /// Releases every key still held (call when the window loses focus).
    pub fn release_all_keys(&self) {
        self.input(InputCmd::ReleaseAll);
    }

    /// Tells the guest the host's Caps Lock state (call when the window gains focus).
    pub fn sync_modifiers(&self, caps_lock: bool) {
        self.input(InputCmd::SyncModifiers(caps_lock));
    }

    /// Absolute pointer position in guest pixels (the button state is tracked from
    /// `mouse_button`).
    pub fn mouse_move(&self, x: u32, y: u32) {
        if !self.flags.inputs_up.load(Ordering::SeqCst) {
            return;
        }
        let mut pending = self
            .flags
            .pending_move
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // one Move in the queue at a time; it sends whatever position is latest by then
        if pending.replace((x, y)).is_none() {
            drop(pending);
            self.send_input(InputCmd::Move);
        }
    }

    /// SPICE button numbers: 1 left, 2 middle, 3 right, 6 side, 7 extra.
    pub fn mouse_button(&self, button: u8, down: bool) {
        self.input(InputCmd::Button(button, down));
    }

    /// Wheel notches: positive scrolls up, negative down.
    pub fn scroll(&self, dy: i32) {
        self.input(InputCmd::Scroll(dy));
    }

    /// Puts text on the guest clipboard. Before the agent is ready the latest text is kept and
    /// sent once it is.
    pub fn set_clipboard_text(&self, text: String) {
        let _ = self.main.send(MainCmd::Clipboard(text));
    }

    /// Asks the guest to resize its screen. Before the agent is ready the latest size is kept
    /// and sent once it is (also again after the agent reconnects).
    pub fn request_resize(&self, width: u32, height: u32) {
        let _ = self.main.send(MainCmd::Resize(width, height));
    }

    /// Hidden (background, minimized): no `on_frame` and no audio samples. Showing it again
    /// brings a frame at once.
    pub fn set_visible(&self, visible: bool) {
        let was = self.flags.visible.swap(visible, Ordering::SeqCst);
        if visible && !was {
            self.flags.force_frame.store(true, Ordering::SeqCst);
        }
    }

    /// Ends the session; `on_closed(None)` follows. Dropping the `Session` does the same.
    pub fn close(&self) {
        if let Some(tx) = self
            .close
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = tx.send(());
        }
    }
}

async fn start(
    remote: RemoteConfig,
    project: String,
    vm: String,
    force: bool,
    options: SessionOptions,
    delegate: Arc<dyn SessionDelegate>,
) -> Result<Arc<Session>, CoreError> {
    let vm = Vm {
        name: vm,
        project,
        status: String::new(),
        location: String::new(),
    };
    let op = open_console(&remote.into(), &vm, force).await?;
    let mut ms = op.connect_channel().await?;
    timeout(
        LINK_TIMEOUT,
        link(&mut ms, 0, SPICE_CHANNEL_MAIN, 0, &MAIN_CAPS),
    )
    .await
    .map_err(|_| CoreError::Io {
        msg: "SPICE link timed out".into(),
    })??;

    let (main_tx, main_rx) = mpsc::unbounded_channel();
    let (inputs_tx, inputs_rx) = mpsc::unbounded_channel();
    let (close_tx, close_rx) = oneshot::channel();
    let flags = Arc::new(Flags {
        visible: AtomicBool::new(true),
        ..Flags::default()
    });
    let shared = Arc::new(Shared {
        delegate,
        flags: flags.clone(),
    });
    let keymap = KeymapOptions {
        option_as_altgr: options.option_as_altgr,
    };
    tokio::spawn(run(op, ms, shared, keymap, main_rx, inputs_rx, close_rx));
    Ok(Arc::new(Session {
        main: main_tx,
        inputs: inputs_tx,
        flags,
        close: Mutex::new(Some(close_tx)),
    }))
}

/// The supervisor: runs the main channel, links the others once the server lists them, and
/// ends everything (then `on_closed`) when the session is over.
async fn run(
    op: ConsoleOp,
    main_stream: SpiceStream,
    shared: Arc<Shared>,
    keymap: KeymapOptions,
    main_rx: mpsc::UnboundedReceiver<MainCmd>,
    inputs_rx: mpsc::UnboundedReceiver<InputCmd>,
    mut close_rx: oneshot::Receiver<()>,
) {
    let d = shared.delegate.clone();
    let (list_tx, list_rx) = oneshot::channel();
    let main_chan = MainChan {
        st: MainState::default(),
        shared: shared.clone(),
        list: Some(list_tx),
        ready: false,
        size: None,
        clip: None,
    };
    let mut main = tokio::spawn(drive(main_stream, "main", main_chan, main_rx, vec![]));
    let mut tasks = JoinSet::new();

    let linked = tokio::select! {
        r = ending(&mut close_rx, &mut main, &op) => Err(r),
        l = link_channels(&op, list_rx) => Ok(l),
    };
    let reason = match linked {
        Err(r) => r,
        Ok(linked) => {
            // channel state is owned here, so the app sees the updates in order
            let mut state = ChannelState::default();
            linked.iter().for_each(|l| set_up(&mut state, l.0, true));
            // before the app hears of it, so input sent from the callback is not dropped
            shared.flags.inputs_up.store(state.inputs, Ordering::SeqCst);
            d.on_channels(state);
            let (down_tx, mut down_rx) = mpsc::unbounded_channel();
            let mut inputs_rx = Some(inputs_rx);
            for (ty, s, caps) in linked {
                let sh = shared.clone();
                let down = down_tx.clone();
                match ty {
                    SPICE_CHANNEL_DISPLAY => {
                        let ch = DisplayChan {
                            surfaces: HashMap::new(),
                            caches: ImageCaches::default(),
                            shared: sh.clone(),
                        };
                        let start = display_start(&caps);
                        let (_, rx) = mpsc::unbounded_channel::<()>();
                        tasks.spawn(watch(down, ty, drive(s, "display", ch, rx, start)));
                    }
                    SPICE_CHANNEL_CURSOR => {
                        let ch = CursorChan {
                            st: CursorState::default(),
                            shared: sh.clone(),
                            last: None,
                        };
                        let (_, rx) = mpsc::unbounded_channel::<()>();
                        tasks.spawn(watch(down, ty, drive(s, "cursor", ch, rx, vec![])));
                    }
                    SPICE_CHANNEL_PLAYBACK => {
                        let ch = PlaybackChan {
                            st: PlaybackState::default(),
                            shared: sh.clone(),
                        };
                        let (_, rx) = mpsc::unbounded_channel::<()>();
                        tasks.spawn(watch(down, ty, drive(s, "playback", ch, rx, vec![])));
                    }
                    SPICE_CHANNEL_INPUTS => {
                        let Some(rx) = inputs_rx.take() else { continue };
                        let ch = InputsChan {
                            st: InputsState::default(),
                            flags: sh.flags.clone(),
                            keymap,
                            held: Vec::new(),
                        };
                        tasks.spawn(watch(down, ty, drive(s, "inputs", ch, rx, vec![])));
                    }
                    _ => {}
                }
            }
            // no inputs channel: nothing may wait for it
            drop(inputs_rx);
            loop {
                tokio::select! {
                    r = ending(&mut close_rx, &mut main, &op) => break r,
                    Some(ty) = down_rx.recv() => {
                        if ty == SPICE_CHANNEL_INPUTS {
                            shared.flags.inputs_up.store(false, Ordering::SeqCst);
                        }
                        set_up(&mut state, ty, false);
                        d.on_channels(state);
                    }
                }
            }
        }
    };
    main.abort();
    let _ = main.await;
    tasks.shutdown().await;
    drop(op);
    shared.flags.inputs_up.store(false, Ordering::SeqCst);
    // the tasks are gone: after this the delegate is only held by `d`, dropped on return
    drop(shared);
    d.on_closed(reason);
}

/// Waits for the end of the session: `None` when the app closed it.
async fn ending(
    close_rx: &mut oneshot::Receiver<()>,
    main: &mut JoinHandle<Result<(), SpiceError>>,
    op: &ConsoleOp,
) -> Option<String> {
    tokio::select! {
        _ = close_rx => None,
        r = main => Some(match r {
            Ok(Err(e)) => format!("main channel: {e}"),
            Ok(Ok(())) => "main channel closed".into(),
            Err(e) => format!("main channel: {e}"),
        }),
        _ = op.closed() => Some("the server closed the console".into()),
    }
}

/// Links the channels this client uses (first display, inputs, cursor, playback) once the
/// main channel has the list. A channel that fails to link is left out; `on_channels` reports
/// the result. Returns `(type, stream, server channel caps)` of each linked channel.
async fn link_channels(
    op: &ConsoleOp,
    list: oneshot::Receiver<ChannelList>,
) -> Vec<(u8, SpiceStream, Vec<u32>)> {
    let Ok((session_id, channels)) = list.await else {
        // the main task ended first: `ending` reports why
        return std::future::pending().await;
    };
    let wanted = channels.into_iter().filter(|&(ty, id)| {
        id == 0
            && [
                SPICE_CHANNEL_DISPLAY,
                SPICE_CHANNEL_INPUTS,
                SPICE_CHANNEL_CURSOR,
                SPICE_CHANNEL_PLAYBACK,
            ]
            .contains(&ty)
    });
    let links = wanted.map(|(ty, id)| async move {
        let r = async {
            let mut s = op.connect_channel().await.map_err(|e| e.to_string())?;
            let lr = timeout(LINK_TIMEOUT, link(&mut s, session_id, ty, id, caps_for(ty)))
                .await
                .map_err(|_| "link timed out".to_string())?
                .map_err(|e| e.to_string())?;
            Ok::<_, String>((ty, s, lr.server_channel_caps))
        }
        .await;
        r.inspect_err(|e| eprintln!("otterspice: channel {ty} not linked: {e}"))
            .ok()
    });
    futures_util::future::join_all(links)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// Runs a linked non-main channel and reports it to the supervisor when it ends (an error
/// there is not fatal).
async fn watch(
    down: mpsc::UnboundedSender<u8>,
    ty: u8,
    chan: impl Future<Output = Result<(), SpiceError>>,
) {
    if let Err(e) = chan.await {
        eprintln!("otterspice: channel {ty} ended: {e}");
    }
    let _ = down.send(ty);
}

/// One channel's behaviour on top of [`drive`].
trait Channel: Send + 'static {
    type Cmd: Send + 'static;
    /// Handles one message (base messages already went through `common::handle`). An error
    /// is about this message only: it is logged and dropped.
    fn on_msg(&mut self, ty: u16, body: &[u8]) -> Result<Vec<Outgoing>, SpiceError>;
    fn on_cmd(&mut self, _cmd: Self::Cmd) -> Vec<Outgoing> {
        Vec::new()
    }
    /// Called every [`FRAME_INTERVAL`].
    fn on_tick(&mut self) {}
}

/// Aborts the task when dropped (the reader of an aborted channel task).
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs a linked channel: sends `start`, then handles messages, commands and ticks until the
/// stream fails or closes. Only transport errors end it.
async fn drive<S, C>(
    s: S,
    name: &'static str,
    mut ch: C,
    mut cmds: mpsc::UnboundedReceiver<C::Cmd>,
    start: Vec<Outgoing>,
) -> Result<(), SpiceError>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
    C: Channel,
{
    let (mut rd, mut wr) = tokio::io::split(s);
    // read_msg is not cancel safe, so it runs in a task of its own
    let (tx, mut rx) = mpsc::channel(16);
    let _reader = AbortOnDrop(tokio::spawn(async move {
        loop {
            let m = read_msg(&mut rd).await;
            let failed = m.is_err();
            if tx.send(m).await.is_err() || failed {
                break;
            }
        }
    }));
    for m in start {
        write_msg(&mut wr, m.ty, &m.body).await?;
    }
    let mut ack = AckState::default();
    let mut tick = interval(FRAME_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut cmds_open = true;
    loop {
        let out = tokio::select! {
            m = rx.recv() => {
                let (ty, body) = m.expect("the reader sends its error before it stops")?;
                let mut out = common::handle((ty, &body), &mut ack).unwrap_or_else(|e| {
                    eprintln!("otterspice: {name}: dropped message {ty}: {e}");
                    Vec::new()
                });
                match ch.on_msg(ty, &body) {
                    Ok(o) => out.extend(o),
                    Err(e) => eprintln!("otterspice: {name}: dropped message {ty}: {e}"),
                }
                out
            }
            c = cmds.recv(), if cmds_open => match c {
                Some(c) => ch.on_cmd(c),
                None => {
                    cmds_open = false;
                    Vec::new()
                }
            },
            _ = tick.tick() => {
                ch.on_tick();
                Vec::new()
            }
        };
        for m in out {
            write_msg(&mut wr, m.ty, &m.body).await?;
        }
    }
}

/// What an agent call queued, or nothing (logged) when it was refused.
fn agent_out(r: Result<Vec<Outgoing>, crate::agent::AgentError>) -> Vec<Outgoing> {
    r.unwrap_or_else(|e| {
        eprintln!("otterspice: agent: {e}");
        Vec::new()
    })
}

struct MainChan {
    st: MainState,
    shared: Arc<Shared>,
    /// Hands `(session id, channel list)` to the supervisor at CHANNELS_LIST.
    list: Option<oneshot::Sender<ChannelList>>,
    /// The agent announced its capabilities.
    ready: bool,
    /// Last `request_resize`, sent (again) whenever the agent becomes ready.
    size: Option<(u32, u32)>,
    /// Clipboard text set before the agent was ready (latest wins), sent when it is.
    clip: Option<String>,
}

impl MainChan {
    fn agent_events(&mut self) -> Vec<Outgoing> {
        let d = self.shared.delegate.clone();
        let mut out = Vec::new();
        for e in self.st.agent.take_events() {
            match e {
                // a (re)connected agent is not usable until it announces itself
                AgentEvent::AgentConnected(_) => {
                    if std::mem::take(&mut self.ready) {
                        d.on_agent(false);
                    }
                }
                AgentEvent::AgentReady => {
                    self.ready = true;
                    d.on_agent(true);
                    if let Some((w, h)) = self.size {
                        out.extend(agent_out(self.st.agent.set_monitor_size(w, h)));
                    }
                    if let Some(t) = self.clip.take() {
                        out.extend(agent_out(self.st.agent.set_clipboard_text(t)));
                    }
                }
                AgentEvent::ClipboardOffered => {
                    out.extend(agent_out(self.st.agent.request_clipboard()));
                }
                AgentEvent::ClipboardText(t) => d.on_clipboard_text(t),
                AgentEvent::ClipboardFailed | AgentEvent::ClipboardReleased => {}
                AgentEvent::Dropped(why) => eprintln!("otterspice: agent: dropped: {why}"),
            }
        }
        out
    }
}

impl Channel for MainChan {
    type Cmd = MainCmd;

    fn on_msg(&mut self, ty: u16, body: &[u8]) -> Result<Vec<Outgoing>, SpiceError> {
        let mut out = handle_main((ty, body), &mut self.st)?;
        if ty == SPICE_MSG_MAIN_CHANNELS_LIST
            && let Some(l) = self.list.take()
        {
            let _ = l.send((self.st.session_id, self.st.channels.clone()));
        }
        out.extend(self.agent_events());
        Ok(out)
    }

    fn on_cmd(&mut self, cmd: MainCmd) -> Vec<Outgoing> {
        match cmd {
            MainCmd::Clipboard(t) if !self.ready => {
                self.clip = Some(t);
                Vec::new()
            }
            MainCmd::Clipboard(t) => agent_out(self.st.agent.set_clipboard_text(t)),
            MainCmd::Resize(w, h) => {
                self.size = Some((w, h));
                if !self.ready {
                    return Vec::new();
                }
                agent_out(self.st.agent.set_monitor_size(w, h))
            }
        }
    }
}

struct DisplayChan {
    surfaces: HashMap<u32, Surface>,
    caches: ImageCaches,
    shared: Arc<Shared>,
}

impl Channel for DisplayChan {
    type Cmd = ();

    fn on_msg(&mut self, ty: u16, body: &[u8]) -> Result<Vec<Outgoing>, SpiceError> {
        let size =
            |s: &HashMap<u32, Surface>| s.values().find(|s| s.primary).map(|s| (s.width, s.height));
        let before = size(&self.surfaces);
        let out = handle_display((ty, body), &mut self.surfaces, &mut self.caches);
        if size(&self.surfaces).is_some_and(|now| Some(now) != before) {
            // a new primary surface is not dirty: the app still needs a frame at the new size
            self.shared.flags.force_frame.store(true, Ordering::SeqCst);
        }
        out
    }

    fn on_tick(&mut self) {
        if !self.shared.flags.visible.load(Ordering::SeqCst) {
            return;
        }
        let Some(s) = self.surfaces.values_mut().find(|s| s.primary) else {
            return;
        };
        let force = self.shared.flags.force_frame.swap(false, Ordering::SeqCst);
        if s.take_dirty().is_some() || force {
            // shortcut: pełna kopia ramki przez FFI, przejść na IOSurface/wspólną pamięć, gdy profil pokaże >10% CPU przy 1440p
            // (in fact ~3 copies per frame: this clone, the RustBuffer, Swift's Data)
            self.shared
                .delegate
                .on_frame(s.width, s.height, s.stride, s.pixels.clone());
        }
    }
}

struct CursorChan {
    st: CursorState,
    shared: Arc<Shared>,
    /// What the app was last told: shape, hot spot, visible.
    last: Option<(Option<CursorImage>, (u16, u16), bool)>,
}

impl Channel for CursorChan {
    type Cmd = ();

    fn on_msg(&mut self, ty: u16, body: &[u8]) -> Result<Vec<Outgoing>, SpiceError> {
        handle_cursor((ty, body), &mut self.st)?;
        let now = (self.st.shape.clone(), self.st.hot, self.st.visible);
        if self.last.as_ref() != Some(&now) {
            let (w, h, bgra) = now.0.as_ref().map_or((0, 0, Vec::new()), |i| {
                (u32::from(i.width), u32::from(i.height), i.bgra.to_vec())
            });
            self.shared.delegate.on_cursor(
                w,
                h,
                u32::from(now.1.0),
                u32::from(now.1.1),
                bgra,
                now.2,
            );
            self.last = Some(now);
        }
        Ok(Vec::new())
    }
}

struct PlaybackChan {
    st: PlaybackState,
    shared: Arc<Shared>,
}

impl Channel for PlaybackChan {
    type Cmd = ();

    fn on_msg(&mut self, ty: u16, body: &[u8]) -> Result<Vec<Outgoing>, SpiceError> {
        let d = &self.shared.delegate;
        for e in handle_playback((ty, body), &mut self.st) {
            match e {
                playback::AudioEvent::AudioStart { rate, channels } => {
                    d.on_audio(AudioEvent::Start {
                        rate,
                        // handle_playback accepts at most 8 channels
                        channels: channels as u8,
                    })
                }
                playback::AudioEvent::AudioData(samples) => {
                    if self.shared.flags.visible.load(Ordering::SeqCst) {
                        d.on_audio(AudioEvent::Data { samples });
                    }
                }
                playback::AudioEvent::AudioStop => d.on_audio(AudioEvent::Stop),
                playback::AudioEvent::Dropped(why) => {
                    eprintln!("otterspice: playback: dropped: {why}")
                }
            }
        }
        Ok(Vec::new())
    }
}

struct InputsChan {
    st: InputsState,
    flags: Arc<Flags>,
    keymap: KeymapOptions,
    /// Scancodes down, for `release_all_keys`.
    held: Vec<u32>,
}

impl Channel for InputsChan {
    type Cmd = InputCmd;

    fn on_msg(&mut self, ty: u16, body: &[u8]) -> Result<Vec<Outgoing>, SpiceError> {
        handle_inputs((ty, body), &mut self.st)
    }

    fn on_cmd(&mut self, cmd: InputCmd) -> Vec<Outgoing> {
        self.flags.queued.fetch_sub(1, Ordering::SeqCst);
        match cmd {
            InputCmd::Key(kc, down) => {
                let Some(sc) = mac_keycode_to_scancode_with(kc, self.keymap) else {
                    return Vec::new();
                };
                self.held.retain(|&h| h != sc);
                if down {
                    self.held.push(sc);
                    key_down(sc).into_iter().collect()
                } else {
                    key_up(sc).into_iter().collect()
                }
            }
            InputCmd::ReleaseAll => self.held.drain(..).filter_map(key_up).collect(),
            InputCmd::SyncModifiers(caps) => {
                let caps = if caps { MODIFIER_CAPS_LOCK } else { 0 };
                let flags = self.st.modifiers & (MODIFIER_SCROLL_LOCK | MODIFIER_NUM_LOCK) | caps;
                self.st.key_modifiers(flags).into_iter().collect()
            }
            InputCmd::Move => match self.flags.take_move() {
                Some((x, y)) => self.st.mouse_position(x, y, 0),
                None => Vec::new(),
            },
            InputCmd::MoveTo(x, y) => self.st.mouse_position(x, y, 0),
            InputCmd::Button(b, down) => {
                let button = match b {
                    1 => MouseButton::Left,
                    2 => MouseButton::Middle,
                    3 => MouseButton::Right,
                    6 => MouseButton::Side,
                    7 => MouseButton::Extra,
                    _ => return Vec::new(),
                };
                if down {
                    self.st.mouse_press(button)
                } else {
                    self.st.mouse_release(button)
                }
            }
            InputCmd::Scroll(dy) => (0..dy.unsigned_abs().min(MAX_SCROLL_NOTCHES))
                .flat_map(|_| self.st.wheel(dy > 0))
                .collect(),
        }
    }
}
