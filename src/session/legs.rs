//! Connection legs that outlive the race.
//!
//! The client races several legs (relay, WebRTC, TCP punch, UDP, sym) and takes the first. With
//! multipath the others must not be cancelled: `LegTee::tee` runs a leg as a task of its own and
//! gives the race a future of its result. While the race still waits for it, the result goes
//! there, exactly as without the tee. Once the race has dropped it (it won elsewhere), the result
//! goes to the `LegSet` instead, which the session owns. Dropping or cancelling the set aborts
//! every leg still running.

use std::sync::{Arc, Mutex};

use hbb_common::{
    anyhow::anyhow,
    futures::{future::BoxFuture, FutureExt},
    log,
    tokio::{
        self,
        sync::{mpsc, oneshot},
        task::JoinHandle,
    },
    ResultType,
};

type Tasks = Arc<Mutex<Vec<JoinHandle<()>>>>;

/// The session's end: later successes of the legs, and the means to cancel what still runs.
pub struct LegSet<T> {
    late: mpsc::UnboundedReceiver<T>,
    tasks: Tasks,
}

/// The race's end: starts legs. Cheap to clone.
#[derive(Clone)]
pub struct LegTee<T> {
    late: mpsc::UnboundedSender<T>,
    tasks: Tasks,
}

pub fn leg_set<T>() -> (LegSet<T>, LegTee<T>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let tasks: Tasks = Default::default();
    (LegSet { late: rx, tasks: tasks.clone() }, LegTee { late: tx, tasks })
}

impl<T: Send + 'static> LegTee<T> {
    /// Starts `fut` now, as a task. The returned future is its result for the race; if the race
    /// drops it first and the leg then succeeds, the result is queued on the `LegSet`.
    pub fn tee(&self, fut: BoxFuture<'static, ResultType<T>>) -> BoxFuture<'static, ResultType<T>> {
        let (tx, rx) = oneshot::channel::<ResultType<T>>();
        let late = self.late.clone();
        let task = tokio::spawn(async move {
            match tx.send(fut.await) {
                Ok(()) => {}
                // The race is not waiting any more: a success is for the session.
                Err(Ok(leg)) => {
                    let _ = late.send(leg);
                }
                Err(Err(e)) => log::debug!("later leg failed: {e}"),
            }
        });
        let mut tasks = self.tasks.lock().unwrap();
        tasks.retain(|t| !t.is_finished());
        tasks.push(task);
        async move { rx.await.unwrap_or_else(|_| Err(anyhow!("leg cancelled"))) }.boxed()
    }
}

impl<T> LegSet<T> {
    /// The next leg that succeeded after the race ended; `None` when no leg is left.
    pub async fn next(&mut self) -> Option<T> {
        self.late.recv().await
    }

    /// Aborts every leg still running and drops what has not been taken.
    pub fn cancel(&mut self) {
        for t in self.tasks.lock().unwrap().drain(..) {
            t.abort();
        }
        self.late.close();
        while self.late.try_recv().is_ok() {}
    }
}

impl<T> Drop for LegSet<T> {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::tokio::time::{sleep, Duration};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn after(ms: u64, v: &'static str) -> BoxFuture<'static, ResultType<&'static str>> {
        async move {
            sleep(Duration::from_millis(ms)).await;
            Ok(v)
        }
        .boxed()
    }

    #[tokio::test]
    async fn the_race_gets_the_result_while_it_waits() {
        let (mut set, tee) = leg_set();
        let got = tee.tee(after(10, "relay")).await.unwrap();
        assert_eq!(got, "relay");
        drop(tee);
        sleep(Duration::from_millis(20)).await;
        assert!(set.next().await.is_none(), "nothing late, no leg left");
    }

    #[tokio::test]
    async fn relay_first_then_direct_arrives_through_the_set() {
        let (mut set, tee) = leg_set();
        let relay = tee.tee(after(10, "relay"));
        let direct = tee.tee(after(80, "direct"));
        // The race takes the first and drops the other.
        let winner = hbb_common::futures::future::select_ok(vec![relay, direct]).await.unwrap().0;
        assert_eq!(winner, "relay");
        assert_eq!(set.next().await, Some("direct"));
        drop(tee);
        assert!(set.next().await.is_none());
    }

    #[tokio::test]
    async fn failed_late_leg_delivers_nothing() {
        let (mut set, tee) = leg_set::<&'static str>();
        let ok = tee.tee(after(5, "relay"));
        let bad = tee.tee(
            async {
                sleep(Duration::from_millis(30)).await;
                Err(anyhow!("refused"))
            }
            .boxed(),
        );
        let _ = hbb_common::futures::future::select_ok(vec![ok, bad]).await.unwrap();
        drop(tee);
        assert!(set.next().await.is_none());
    }

    struct Flag(Arc<AtomicBool>);
    impl Drop for Flag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn pending_with(flag: Arc<AtomicBool>) -> BoxFuture<'static, ResultType<&'static str>> {
        async move {
            let _f = Flag(flag);
            std::future::pending::<()>().await;
            Ok("never")
        }
        .boxed()
    }

    #[tokio::test]
    async fn dropping_the_set_cancels_every_leg() {
        let (set, tee) = leg_set();
        let (a, b) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let _ra = tee.tee(pending_with(a.clone()));
        let _rb = tee.tee(pending_with(b.clone()));
        sleep(Duration::from_millis(10)).await;
        assert!(!a.load(Ordering::SeqCst));
        drop(set); // the session closed
        sleep(Duration::from_millis(30)).await;
        assert!(a.load(Ordering::SeqCst) && b.load(Ordering::SeqCst), "legs were dropped");
    }

    #[tokio::test]
    async fn cancel_after_the_peer_declines_stops_legs_and_drops_what_was_queued() {
        let (mut set, tee) = leg_set();
        let flag = Arc::new(AtomicBool::new(false));
        let _r = tee.tee(pending_with(flag.clone()));
        let done = tee.tee(after(5, "queued"));
        drop(done); // lost the race, finishes later
        sleep(Duration::from_millis(30)).await;
        set.cancel();
        sleep(Duration::from_millis(20)).await;
        assert!(flag.load(Ordering::SeqCst));
        assert!(set.next().await.is_none(), "the queued leg was dropped too");
    }
}
