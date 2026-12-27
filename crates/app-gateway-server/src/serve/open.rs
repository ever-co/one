//! What stays open: a streamed answer and a WebSocket. The core is asked again whether it may stay
//! ([`Event::StillOpen`], S2 section 2, step 10), and the stream is bound to the task that asks: when the
//! task ends, by an answer of the core, by a fault or because the program goes, the stream ends with it
//! (decision 95, the server form's part).

use std::error::Error;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use ever_one_app_gateway_core::{Decision, Event, Open};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::oneshot;

use super::Ctx;
use super::pool::Back;
use crate::shell::Nothing;

/// Why something open ended before its two ends were done.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Ended {
    /// The core said so, with this code of S2 section 6.
    #[error("the gateway ended it: {0}")]
    Said(&'static str),
    /// The task that asks the core is gone: a fault, or the end of the program.
    #[error("the gateway can no longer ask whether it may stay")]
    Unchecked,
}

/// The end of something open, as the stream sees it.
pub(crate) struct Watch(Option<oneshot::Receiver<&'static str>>);

impl Watch {
    /// Whether it has to end now. Ready once, then never again.
    fn poll_end(&mut self, cx: &mut Context<'_>) -> Poll<Ended> {
        let Some(end) = self.0.as_mut() else {
            return Poll::Pending;
        };
        let said = std::task::ready!(Pin::new(end).poll(cx));
        self.0 = None;
        Poll::Ready(said.map_or(Ended::Unchecked, Ended::Said))
    }

    /// The same, as a future.
    async fn ended(&mut self) -> Ended {
        std::future::poll_fn(|cx| self.poll_end(cx)).await
    }
}

/// Starts the questions for `open`. The stream that holds the [`Watch`] ends when they end; when the
/// stream is done first, the questions stop.
pub(crate) fn watch(ctx: &Arc<Ctx>, open: Open) -> Watch {
    let (tell, end) = oneshot::channel();
    ctx.tasks.spawn(ask(Arc::clone(ctx), open, tell));
    Watch(Some(end))
}

/// Asks the core again, every [`super::Limits::recheck`], until it says no.
async fn ask(ctx: Arc<Ctx>, open: Open, mut tell: oneshot::Sender<&'static str>) {
    loop {
        tokio::select! {
            () = tell.closed() => return,
            () = ctx.cut.cancelled() => {
                let _gone = tell.send("gateway_draining");
                return;
            }
            () = tokio::time::sleep(ctx.limits.recheck) => {}
        }
        let mut nothing = Nothing;
        let asked = ctx
            .shell
            .event(Event::StillOpen(open.clone()), (ctx.clock)(), &mut nothing);
        let code = match asked.await {
            Ok(Decision::Stay) => continue,
            Ok(Decision::End { code }) => code,
            Ok(Decision::Answer(reply)) => {
                tracing::debug!(status = reply.status, "what was open ends");
                "ended"
            }
            Ok(other) => {
                tracing::error!(
                    ?other,
                    "the core answered a question of something open with this"
                );
                "ended"
            }
            Err(error) => {
                tracing::warn!(%error, "no answer whether something open may stay");
                "gateway_unavailable"
            }
        };
        let _gone = tell.send(code);
        return;
    }
}

/// The body of an app's answer, streamed as it comes and cut when the core says so. Read to its end, its
/// connection goes back to the pool.
pub(crate) struct Checked {
    body: Incoming,
    watch: Watch,
    back: Option<Back>,
}

impl Checked {
    pub(crate) fn new(body: Incoming, watch: Watch, back: Back) -> Self {
        let mut checked = Self {
            body,
            watch,
            back: Some(back),
        };
        // A body that is empty from the start is never read: its connection may go back now.
        checked.ended();
        checked
    }

    fn ended(&mut self) {
        if self.body.is_end_stream()
            && let Some(back) = self.back.take()
        {
            back.give();
        }
    }
}

impl Body for Checked {
    type Data = Bytes;
    type Error = Box<dyn Error + Send + Sync>;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();
        if let Poll::Ready(ended) = this.watch.poll_end(cx) {
            this.back = None;
            return Poll::Ready(Some(Err(ended.into())));
        }
        let polled = Pin::new(&mut this.body).poll_frame(cx);
        match &polled {
            Poll::Ready(Some(Ok(_))) => this.ended(),
            Poll::Ready(None) => {
                if let Some(back) = this.back.take() {
                    back.give();
                }
            }
            Poll::Ready(Some(Err(_))) => this.back = None,
            Poll::Pending => {}
        }
        polled.map_err(Into::into)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// Carries the bytes of a WebSocket both ways until one end closes it or the core ends it. Nothing is
/// read in them: whatever the two ends say is theirs.
pub(crate) async fn carry<A, B>(mut person: A, mut app: B, mut watch: Watch) -> Result<(), Ended>
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    B: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let ended = tokio::select! {
        carried = tokio::io::copy_bidirectional(&mut person, &mut app) => {
            if let Err(error) = carried {
                tracing::debug!(%error, "a WebSocket closed");
            }
            return Ok(());
        }
        ended = watch.ended() => ended,
    };
    let _closed = tokio::join!(person.shutdown(), app.shutdown());
    Err(ended)
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncReadExt as _;

    use super::*;

    #[tokio::test]
    async fn what_stays_open_ends_when_its_questions_end() {
        let (tell, end) = oneshot::channel::<&'static str>();
        let mut watch = Watch(Some(end));
        drop(tell);
        assert_eq!(
            watch.ended().await,
            Ended::Unchecked,
            "the asking task is gone"
        );
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(watch.poll_end(&mut cx).is_pending(), "ready once");
    }

    #[tokio::test]
    async fn a_websocket_that_the_core_ends_is_cut_on_both_sides() {
        let (person, mut person_end) = tokio::io::duplex(64);
        let (app, mut app_end) = tokio::io::duplex(64);
        let (tell, end) = oneshot::channel();
        let carried = tokio::spawn(carry(person, app, Watch(Some(end))));
        person_end.write_all(b"hello").await.expect("written");
        let mut heard = [0_u8; 5];
        app_end.read_exact(&mut heard).await.expect("carried");
        assert_eq!(&heard, b"hello");
        tell.send("no_access").expect("the carrier waits");
        let ended = carried.await.expect("the task");
        assert_eq!(ended, Err(Ended::Said("no_access")));
        let mut rest = Vec::new();
        assert_eq!(person_end.read_to_end(&mut rest).await.expect("closed"), 0);
        assert_eq!(app_end.read_to_end(&mut rest).await.expect("closed"), 0);
    }
}
