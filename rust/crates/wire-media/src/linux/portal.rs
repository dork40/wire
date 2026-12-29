//! Asks the desktop for a screen or window: GNOME, KDE and everything else that has the ScreenCast portal. The desktop
//! shows its own dialog, and the user chooses there. We never learn what else there is.
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::Duration;

use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, ResponseError, Session};
use ashpd::{Error, zbus};
use futures_util::StreamExt;
use tokio::sync::mpsc;

use crate::video::Result;

/// How long the user may think about it.
const DIALOG: Duration = Duration::from_secs(120);
/// Everything else the desktop has to do.
const ANSWER: Duration = Duration::from_secs(10);

type Reply = SyncSender<Result<OwnedFd>>;

/// What the user has chosen. The desktop shows that something is shared for as long as this exists.
pub struct Chosen {
    pub stream: Stream,
    orders: Option<mpsc::UnboundedSender<Reply>>,
    ended: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

fn text(error: Error) -> String {
    match error {
        Error::Response(ResponseError::Cancelled) => "you chose nothing in the dialog of the desktop".into(),
        Error::Response(ResponseError::Other) => "the desktop does not allow sharing the screen".into(),
        Error::PortalNotFound(_) => {
            "this desktop has no portal for sharing (xdg-desktop-portal and the part for your desktop)".into()
        }
        other => format!("the desktop cannot share the screen: {other}"),
    }
}

async fn within<T>(limit: Duration, what: impl Future<Output = std::result::Result<T, Error>>) -> Result<T> {
    let answer = tokio::time::timeout(limit, what).await;
    answer.map_err(|_| "the desktop gave no answer".to_owned())?.map_err(text)
}

/// Where the pictures come from.
#[derive(Clone, Copy, Debug)]
pub struct Stream {
    /// PipeWire's number for it, which may belong to something else later.
    pub node: u32,
    /// One that is never used twice. Older desktops do not say it.
    pub serial: Option<u64>,
    /// In the units of the desktop, which may be larger than pixels.
    pub size: Option<(u32, u32)>,
}

async fn choose(portal: &Screencast, session: &Session<Screencast>, window: bool) -> Result<Stream> {
    let kind = if window { SourceType::WINDOW } else { SourceType::MONITOR };
    // The mouse belongs into the picture, where the desktop can do that.
    let cursors = portal.available_cursor_modes().await.unwrap_or_default();
    let cursor = if cursors.contains(CursorMode::EMBEDDED) { CursorMode::EMBEDDED } else { CursorMode::HIDDEN };
    let options = SelectSourcesOptions::default()
        .set_sources(kind)
        .set_cursor_mode(cursor)
        .set_multiple(false)
        // Asked every time: a permission that stays would be easy to forget.
        .set_persist_mode(PersistMode::DoNot);
    within(ANSWER, async { portal.select_sources(session, options).await?.response() }).await?;
    let start = async { portal.start(session, None, Default::default()).await?.response() };
    let answer = within(DIALOG, start).await?;
    let stream = answer.streams().first().ok_or("the desktop shares nothing")?;
    let size = stream.size().and_then(|(width, height)| Some((width.try_into().ok()?, height.try_into().ok()?)));
    Ok(Stream {
        node: stream.pipe_wire_node_id(),
        serial: stream.pipewire_serial(),
        size: size.filter(|(width, height)| *width > 0 && *height > 0),
    })
}

/// Runs until nobody gives orders any more or the desktop has ended the session. A desktop ends it by itself when the
/// connection is gone, so this has to live as long as the share.
async fn serve(window: bool, tell: SyncSender<Result<Stream>>, mut orders: mpsc::UnboundedReceiver<Reply>) {
    let begin = async {
        let portal = Screencast::with_connection(zbus::Connection::session().await?).await?;
        let session = portal.create_session(Default::default()).await?;
        Ok((portal, session))
    };
    let (portal, session) = match within(ANSWER, begin).await {
        Ok(both) => both,
        Err(problem) => return drop(tell.send(Err(problem))),
    };
    let chosen = tokio::select! {
        chosen = choose(&portal, &session, window) => chosen,
        // Nobody waits for it any more. Closing the session takes the dialog away.
        _ = orders.recv() => Err("stopped".into()),
    };
    let failed = chosen.is_err();
    if tell.send(chosen).is_err() || failed {
        let _ = within(ANSWER, session.close()).await;
        return;
    }
    let Ok(closed) = session.receive_closed().await else { return };
    let mut closed = std::pin::pin!(closed);
    loop {
        tokio::select! {
            order = orders.recv() => match order {
                Some(reply) => {
                    let remote = portal.open_pipe_wire_remote(&session, Default::default());
                    let _ = reply.send(within(ANSWER, remote).await);
                }
                None => break drop(within(ANSWER, session.close()).await),
            },
            // The user has ended it in the desktop, or the window is closed.
            _ = closed.next() => break,
        }
    }
}

impl Chosen {
    /// Opens the dialog and waits for the user, or until `stopped`.
    pub fn ask(window: bool, stopped: &dyn Fn() -> bool) -> Result<Chosen> {
        let (tell, answer) = sync_channel(1);
        let (orders, received) = mpsc::unbounded_channel();
        let ended = Arc::new(AtomicBool::new(false));
        let over = ended.clone();
        let thread = std::thread::spawn(move || {
            match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime.block_on(serve(window, tell, received)),
                Err(error) => drop(tell.send(Err(error.to_string()))),
            }
            over.store(true, Ordering::Relaxed);
        });
        let stream = loop {
            match answer.recv_timeout(Duration::from_millis(50)) {
                Ok(answer) => break answer?,
                Err(RecvTimeoutError::Disconnected) => return Err("the desktop gave no answer".into()),
                Err(RecvTimeoutError::Timeout) if stopped() => {
                    drop(orders);
                    let _ = thread.join();
                    return Err("stopped".into());
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        };
        Ok(Chosen { stream, orders: Some(orders), ended, thread: Some(thread) })
    }

    /// A connection to PipeWire that sees nothing but these pictures.
    pub fn remote(&self) -> Result<OwnedFd> {
        let gone = "sharing was ended in the desktop";
        let (reply, answer) = sync_channel(1);
        self.orders.as_ref().and_then(|orders| orders.send(reply).ok()).ok_or(gone)?;
        answer.recv().unwrap_or_else(|_| Err(gone.into()))
    }

    /// Becomes true when the desktop has ended it.
    pub fn ended(&self) -> Arc<AtomicBool> {
        self.ended.clone()
    }
}

impl Drop for Chosen {
    fn drop(&mut self) {
        // Ends the thread, which closes the session.
        self.orders = None;
        self.thread.take().into_iter().for_each(|thread| drop(thread.join()));
    }
}
