use super::*;

#[derive(Default)]
pub struct Retry {
    failures: usize,
    at: Option<Instant>,
}

impl Retry {
    fn due(&self, service: bool, foreground: bool, requested: bool, now: Instant) -> bool {
        !service && foreground && (requested || self.at.map_or(true, |at| now >= at))
    }

    fn finish(&mut self, answered: bool, now: Instant) {
        self.at = if answered {
            self.failures = 0;
            None
        } else {
            let wait = backoff_base(self.failures);
            self.failures = self.failures.saturating_add(1);
            Some(now + wait)
        };
    }
}

fn allow_failure(last: &mut HashMap<String, Instant>, server: &str, now: Instant) -> bool {
    if last.get(server).map_or(false, |at| {
        now.duration_since(*at) < Duration::from_secs(10)
    }) {
        return false;
    }
    last.insert(server.to_owned(), now);
    true
}

#[cfg(target_os = "android")]
pub use android::*;

#[cfg(target_os = "android")]
mod android {
    use super::*;

    static SERVICE: AtomicBool = AtomicBool::new(false);
    static FOREGROUND: AtomicBool = AtomicBool::new(true);
    static INITIAL_DONE: AtomicBool = AtomicBool::new(false);
    // Set while no entry answered the last pick: one in use then is a guess.
    static UNVERIFIED: AtomicBool = AtomicBool::new(false);
    static REQUESTED: AtomicBool = AtomicBool::new(true);
    pub static RESUMED: AtomicBool = AtomicBool::new(false);
    lazy_static::lazy_static! {
        pub static ref PICK: tokio::sync::Mutex<()> = tokio::sync::Mutex::new(());
        pub static ref SIGNAL: Notify = Notify::new();
        static ref LAST_FAILURE: Mutex<HashMap<String, Instant>> = Default::default();
    }
    pub fn service_mode() -> bool {
        SERVICE.load(Ordering::SeqCst)
    }

    pub fn can_watch() -> bool {
        service_mode() || FOREGROUND.load(Ordering::SeqCst)
    }

    pub async fn set_service_mode(service: bool) {
        let _selection = PICK.lock().await;
        if SERVICE.swap(service, Ordering::SeqCst) != service {
            if service {
                // The watch may be waiting for a signal in the background.
                SIGNAL.notify_one();
            } else {
                request();
            }
        }
    }

    pub fn request() {
        REQUESTED.store(true, Ordering::SeqCst);
        SIGNAL.notify_one();
    }

    pub fn set_app_foreground(foreground: bool) {
        if FOREGROUND.swap(foreground, Ordering::SeqCst) != foreground {
            log::info!("[ENTRY] foreground={foreground}");
            if foreground {
                RESUMED.store(true, Ordering::SeqCst);
            }
            SIGNAL.notify_one();
        }
    }

    pub fn ensure_watch() {
        static STARTED: AtomicBool = AtomicBool::new(false);
        if STARTED.swap(true, Ordering::SeqCst) {
            return;
        }
        request();
        std::thread::spawn(|| {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt.block_on(watch()),
                Err(err) => {
                    STARTED.store(false, Ordering::SeqCst);
                    log::error!("[ENTRY] no runtime for network watch: {err}");
                }
            }
        });
    }

    pub async fn wait_initial_pick() {
        // Long enough for one pick: the near entries' timeout, then the far ones'.
        let _ = timeout(NEAR_TIMEOUT + FAR_TIMEOUT, async {
            while !INITIAL_DONE.load(Ordering::SeqCst) && Config::get_server_entry().is_none() {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    }

    pub fn dial_failed(server: &str) {
        if !service_mode()
            && Config::get_server_entry().map_or(false, |entry| {
                socket_client::check_port(entry.id, RENDEZVOUS_PORT) == server
            })
            && allow_failure(&mut LAST_FAILURE.lock().unwrap(), server, Instant::now())
        {
            request();
        }
    }

    /// After a pick: once an entry answers again after none did, or another answers, the
    /// online queries start over and the app is told the way to the servers is back.
    pub fn settle(previous: &Option<ServerEntry>, picked: &Option<ServerEntry>) {
        let unverified = UNVERIFIED.swap(picked.is_none(), Ordering::SeqCst);
        if picked.is_none() || (!unverified && picked == previous) {
            return;
        }
        crate::client::peer_online::reset_backoff();
        #[cfg(feature = "flutter")]
        crate::flutter::push_global_event(
            crate::flutter::APP_TYPE_MAIN,
            "{\"name\":\"network_recovered\"}".into(),
        );
    }

    pub async fn tick(retry: &mut Retry, addrs: &mut HashMap<String, SocketAddr>) -> bool {
        if service_mode() {
            return true;
        }
        if !FOREGROUND.load(Ordering::SeqCst) {
            return false;
        }
        // Taken only once the pick below is sure to run, so that none is lost.
        let requested = REQUESTED.load(Ordering::SeqCst)
            || (RESUMED.load(Ordering::SeqCst) && retry.failures > 0);
        if active()
            && (retry.failures > 0 || !INITIAL_DONE.load(Ordering::SeqCst) || requested)
            && retry.due(false, true, requested, Instant::now())
        {
            let _selection = PICK.lock().await;
            if service_mode() || !FOREGROUND.load(Ordering::SeqCst) {
                return service_mode();
            }
            REQUESTED.store(false, Ordering::SeqCst);
            hbb_common::dns_fallback::invalidate();
            addrs.clear();
            let previous = Config::get_server_entry();
            let picked = pick_inner().await;
            settle(&previous, &picked);
            retry.finish(picked.is_some(), Instant::now());
            if picked.is_none() {
                if Config::get_server_entry().is_none() {
                    fallback();
                }
                log::info!(
                    "[ENTRY] controller unverified; retry in {}s",
                    backoff_base(retry.failures - 1).as_secs()
                );
            }
            INITIAL_DONE.store(true, Ordering::SeqCst);
        }
        FOREGROUND.load(Ordering::SeqCst) || service_mode()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_retry_waits_back_off_and_recovery_resets() {
        let mut retry = Retry::default();
        let mut now = Instant::now();
        assert!(retry.due(false, true, false, now));
        for seconds in [5, 10, 20, 40, 60, 60] {
            retry.finish(false, now);
            assert!(!retry.due(false, true, false, now + Duration::from_secs(seconds - 1)));
            now += Duration::from_secs(seconds);
            assert!(retry.due(false, true, false, now));
        }
        retry.finish(true, now);
        retry.finish(false, now);
        assert!(retry.due(false, true, false, now + Duration::from_secs(5)));
    }

    #[test]
    fn controller_background_and_service_ownership_gate_even_forced_retries() {
        let now = Instant::now();
        let mut retry = Retry::default();
        retry.finish(false, now);
        assert!(!retry.due(false, false, true, now));
        assert!(!retry.due(true, true, true, now));
        assert!(retry.due(false, true, true, now));
        assert!(!retry.due(false, true, false, now));
    }

    #[test]
    fn controller_dial_failures_are_limited_per_current_entry() {
        let now = Instant::now();
        let mut last = HashMap::new();
        assert!(allow_failure(&mut last, "a", now));
        assert!(!allow_failure(&mut last, "a", now + Duration::from_secs(9)));
        assert!(allow_failure(&mut last, "a", now + Duration::from_secs(10)));
        assert!(allow_failure(&mut last, "b", now + Duration::from_secs(10)));
        assert!(!allow_failure(
            &mut last,
            "a",
            now + Duration::from_secs(11)
        ));
    }
}
