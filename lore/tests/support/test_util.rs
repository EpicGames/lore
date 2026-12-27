// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Re-export of the shared test helpers for these tests to use.

#[allow(unused_imports)]
pub use lore_base::test_util::TempDir;

/// A listener on a service socket that stands in for a service, or for a socket a move of the
/// external root holds, and counts the calls and stops that reached it. Stops listening when
/// dropped.
#[allow(dead_code)]
pub struct Replier {
    name: String,
    stopping: std::sync::Arc<std::sync::atomic::AtomicBool>,
    answered: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// How a [`Replier`] answers a call.
enum Calls {
    /// The hello with this build's, then call `i` with `replies[i]`, or the last of them past its
    /// end: the payload of one message, or the bytes of whole messages where `framed` is set.
    Answered { replies: Vec<Vec<u8>>, framed: bool },
    /// The hello with a refusal, as a service whose schemas differ from the client's answers.
    Refused,
    /// With nothing: the connection is closed on the hello, as a service of an older protocol
    /// closes it.
    Unanswered,
}

/// How a [`Replier`] answers a stop.
enum Stops {
    /// With status 0, after which it stops listening, as a service does.
    Honoured,
    /// With `ServiceUnavailable` and the move's reason, as a socket a move holds does, as no
    /// service runs to stop.
    Refused,
    /// With nothing: the connection is closed on the stop.
    Unanswered,
}

#[allow(dead_code)]
impl Replier {
    /// Listens on `name` and answers every request on it with the move reply, and refuses every
    /// stop, as a socket a move of the external root holds does.
    pub fn move_reply(name: &str) -> Replier {
        Replier::with(
            name,
            lore::remote::message::encode_message(&lore::remote::message::MessageToClient::<
                lore_revision::event::LoreEvent,
            >::ExternalRootMove),
        )
    }

    /// Listens on `name` and answers the hello of every request on it with this build's, then the
    /// request with a message of the bytes `payload`. Refuses every stop as a socket a move holds
    /// does.
    pub fn with(name: &str, payload: Vec<u8>) -> Replier {
        let replies = vec![payload];
        Replier::answering(
            name,
            Calls::Answered {
                replies,
                framed: false,
            },
            Stops::Refused,
        )
    }

    /// Listens on `name` as a service of this build: answers its calls in turn with each of
    /// `replies`, the bytes of whole messages as `lore::remote::message::write_payload` writes
    /// them, and honours a stop, after which it stops listening.
    pub fn service(name: &str, replies: Vec<Vec<u8>>) -> Replier {
        Replier::answering(
            name,
            Calls::Answered {
                replies,
                framed: true,
            },
            Stops::Honoured,
        )
    }

    /// Listens on `name` as a service of another build: refuses every call's hello, and honours a
    /// stop, after which it stops listening.
    pub fn other_build(name: &str) -> Replier {
        Replier::answering(name, Calls::Refused, Stops::Honoured)
    }

    /// Listens on `name` as a socket a move by another build holds: refuses every call's hello and
    /// every stop.
    pub fn held_by_another_build(name: &str) -> Replier {
        Replier::answering(name, Calls::Refused, Stops::Refused)
    }

    /// Listens on `name` as a service of an older protocol: closes the connection on every hello
    /// and every stop.
    pub fn older_protocol(name: &str) -> Replier {
        Replier::answering(name, Calls::Unanswered, Stops::Unanswered)
    }

    /// Answers each call as `calls` describes, and each stop as `stops` does.
    fn answering(name: &str, calls: Calls, stops: Stops) -> Replier {
        use std::sync::atomic::Ordering;

        use lore::remote::message::Opening;

        let listener = lore::remote::network::UdsListener::new(name).expect("listen on the socket");
        let stopping = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let answered = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let thread = std::thread::spawn({
            let stopping = stopping.clone();
            let answered = answered.clone();
            move || {
                while let Ok(mut stream) = listener.accept() {
                    if stopping.load(Ordering::SeqCst) {
                        break;
                    }
                    match lore::remote::message::blocking_read_opening(stream.reader()) {
                        Ok(Some(Opening::Hello(_))) => {}
                        Ok(Some(Opening::Stop { .. })) => {
                            answered.fetch_add(1, Ordering::SeqCst);
                            match stops {
                                Stops::Honoured => {
                                    let _ = lore::remote::message::write_stop_result(
                                        stream.writer(),
                                        0,
                                        "",
                                    );
                                    break;
                                }
                                Stops::Refused => {
                                    let _ = lore::remote::message::write_stop_result(
                                        stream.writer(),
                                        lore_error_set::FfiError::ffi_code(
                                            &lore_base::error::ServiceUnavailable {
                                                reason: String::new(),
                                            },
                                        ),
                                        &lore::remote::occupy::stop_refusal(),
                                    );
                                }
                                Stops::Unanswered => {}
                            }
                            continue;
                        }
                        _ => continue,
                    }
                    let (replies, framed) = match &calls {
                        Calls::Answered { replies, framed } => (replies, *framed),
                        Calls::Refused => {
                            answered.fetch_add(1, Ordering::SeqCst);
                            // The call is read before the refusal is written, so that the
                            // connection closes with none of the client's data unread. Windows
                            // resets a connection closed with data unread, and the client can
                            // then fail to read all of the refusal.
                            let _ = lore::remote::message::blocking_read_message::<
                                lore::remote::message::MessageToServer,
                                _,
                            >(stream.reader());
                            let _ = lore::remote::message::write_refusal(
                                stream.writer(),
                                "the Lore service is of another build",
                            );
                            continue;
                        }
                        Calls::Unanswered => {
                            answered.fetch_add(1, Ordering::SeqCst);
                            continue;
                        }
                    };
                    // The hello is answered with this build's before the request is read, as the
                    // service answers it.
                    if lore::remote::message::write_hello(stream.writer()).is_err() {
                        continue;
                    }
                    let request = lore::remote::message::blocking_read_message::<
                        lore::remote::message::MessageToServer,
                        _,
                    >(stream.reader());
                    if let Ok(Some(_)) = request {
                        let turn = answered.fetch_add(1, Ordering::SeqCst);
                        let reply = &replies[turn.min(replies.len() - 1)];
                        if framed {
                            let _ = std::io::Write::write_all(stream.writer(), reply);
                        } else {
                            let _ = lore::remote::message::write_payload(stream.writer(), reply);
                        }
                    }
                }
            }
        });
        Replier {
            name: name.to_string(),
            stopping,
            answered,
            thread: Some(thread),
        }
    }

    /// The calls and stops that have reached it so far.
    pub fn answered(&self) -> usize {
        self.answered.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether it has stopped listening and given up its claim on the socket, as it does once it
    /// honours a stop.
    pub fn has_stopped(&self) -> bool {
        self.thread
            .as_ref()
            .is_none_or(std::thread::JoinHandle::is_finished)
    }
}

/// How long a [`Replier`] dropped is given to stop listening: far longer than it takes to answer
/// a connection, so one that hasn't stopped by then is stuck rather than slow.
const REPLIER_STOPS_WITHIN: std::time::Duration = std::time::Duration::from_secs(120);

/// Stops the listening thread: connects every 100 ms until one connect succeeds, which wakes the
/// thread's accept once it is back there, and joins the thread once it has finished. A thread
/// still running after [`REPLIER_STOPS_WITHIN`] is left running, and fails the test unless the
/// test already fails; it goes on holding the socket name, so later tests on that name may fail
/// too.
impl Drop for Replier {
    fn drop(&mut self) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let Some(thread) = self.thread.take() else {
            return;
        };
        let deadline = std::time::Instant::now() + REPLIER_STOPS_WITHIN;
        let mut connect_at = Some(std::time::Instant::now());
        while !thread.is_finished() {
            let now = std::time::Instant::now();
            if now >= deadline {
                assert!(
                    std::thread::panicking(),
                    "the replier on {} stops listening",
                    self.name
                );
                return;
            }
            if connect_at.is_some_and(|at| now >= at) {
                connect_at = match lore::remote::network::UdsStream::connect(&self.name) {
                    Ok(_) => None,
                    Err(_) => Some(now + std::time::Duration::from_millis(100)),
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let _ = thread.join();
    }
}

/// A socket name unique to one test and one run of this binary.
///
/// Kept short because the name joins the temporary directory into an address
/// that holds 108 bytes. The process suffix keeps two concurrent runs off a
/// single path, where one would find the other's claim.
#[allow(dead_code)]
pub fn socket_name(test: &str) -> String {
    format!("{test}-{}", std::process::id())
}

/// Removes the lock file a claim on `name` leaves behind.
#[allow(dead_code)]
pub fn remove_claim_lock(name: &str) {
    #[cfg(target_family = "unix")]
    use lore::remote::network::unix::uds_sock_path;
    #[cfg(target_os = "windows")]
    use lore::remote::network::windows::uds_sock_path;

    let mut lock = uds_sock_path(name)
        .expect("the socket path is known")
        .into_os_string();
    lock.push(".lock");
    let _ = std::fs::remove_file(lock);
}

/// A fake service on a socket of its own. Dropping it stops the service, then removes the
/// socket's claim lock.
#[allow(dead_code)]
pub struct FakeService {
    socket: String,
    replier: Option<Replier>,
}

#[allow(dead_code)]
impl FakeService {
    /// Starts a fake service with `listen` on a socket named for `test` by [`socket_name`].
    pub fn start(test: &str, listen: impl FnOnce(&str) -> Replier) -> FakeService {
        let socket = socket_name(test);
        FakeService {
            replier: Some(listen(&socket)),
            socket,
        }
    }

    /// The name of the socket the service listens on.
    pub fn socket(&self) -> &str {
        &self.socket
    }
}

impl Drop for FakeService {
    fn drop(&mut self) {
        drop(self.replier.take());
        remove_claim_lock(&self.socket);
    }
}

/// Relays a call over a connection to `socket`, with `callback` as its callback, and returns the
/// call's status. Panics where nothing listens on `socket`, or where the socket hands the call
/// back, as a socket a move of the external root holds does.
#[allow(dead_code)]
pub async fn relay_call(socket: &str, callback: lore::interface::LoreEventCallback) -> i32 {
    let connection =
        lore::remote::network::UdsStream::connect(socket).expect("the fake service listens");
    let relayed = lore::remote::call::run_service_call(
        Some(connection),
        lore_revision::interface::LoreGlobalArgs::default(),
        lore::shared_store::LoreSharedStoreListArgs::default().into(),
        callback,
    )
    .await;
    let lore::remote::call::Relayed::Ran(status) = relayed else {
        panic!("{socket}: the call is handed back");
    };
    status
}

/// The bytes a service writes for `messages`, one frame each.
#[allow(dead_code)]
pub fn framed(
    messages: &[lore::remote::message::MessageToClient<&lore_revision::event::LoreEvent>],
) -> Vec<u8> {
    let mut bytes = Vec::new();
    for message in messages {
        lore::remote::message::write_payload(
            &mut bytes,
            &lore::remote::message::encode_message(message),
        )
        .expect("frame the message");
    }
    bytes
}

/// Registers the shared stores in `stores`, directories that hold a `shared_store` directory, in
/// the registry of the global directory `global`.
#[allow(dead_code)]
pub fn register(global: &std::path::Path, stores: &[&std::path::Path]) {
    let mut registry = lore_revision::shared_store::registry::SharedStoreRegistry::default();
    for store in stores {
        registry
            .register("lore://127.0.0.1:1".to_owned(), store)
            .expect("register the store");
    }
    let directory = global
        .join("data")
        .join(lore_revision::shared_store::SHARED_STORES_DIR);
    std::fs::create_dir_all(&directory).expect("make the registry's directory");
    std::fs::write(
        directory.join(lore_revision::shared_store::registry::REGISTRY),
        toml::to_string(&registry).expect("serialize the registry"),
    )
    .expect("write the registry");
}

/// A hold on the lock of the shared store in `store`, a directory that holds or is to hold a
/// `shared_store` directory, as another process holds it, with the store's `immutable` directory
/// made.
#[allow(dead_code)]
pub async fn hold_store(store: &std::path::Path) -> lore_base::fs::lock::FSLock {
    let immutable = store
        .join(lore_revision::shared_store::SHARED_STORE_DIR)
        .join("immutable");
    std::fs::create_dir_all(&immutable).expect("make the store's immutable directory");
    lore_base::fs::lock::FSLock::acquire_exact_path(&immutable.join("lock"))
        .await
        .expect("hold the store's lock")
}

/// The path a listing of the shared stores gives for the store in `store`, as the registry
/// records it.
#[allow(dead_code)]
pub fn listed_path(store: &std::path::Path) -> String {
    lore_revision::util::path::clean(store.display().to_string())
}

/// An event a callback received, reduced to what a caller reads from it. It is a `Complete`, an
/// `End`, or an event of another kind after the first `End`.
#[allow(dead_code)]
#[derive(Debug, PartialEq)]
pub enum Delivered {
    Complete {
        status: i32,
        error_code: i32,
        has_message: bool,
        has_trace: bool,
    },
    End,
    AfterEnd,
}

/// Reduces the events a callback receives, given in the order it receives them, to
/// [`Delivered`].
#[allow(dead_code)]
#[derive(Default)]
pub struct Classifier {
    ended: bool,
}

#[allow(dead_code)]
impl Classifier {
    /// `event` as a [`Delivered`], where `event` is a `Complete`, an `End`, or an event after the
    /// first `End` given to this classifier. `None` for any other event.
    pub fn classify(&mut self, event: &lore_revision::event::LoreEvent) -> Option<Delivered> {
        use lore_revision::event::LoreEvent;
        let delivered = match event {
            LoreEvent::Complete(data) => Delivered::Complete {
                status: data.status,
                error_code: data.error.error_code,
                has_message: !data.error.message.is_empty(),
                has_trace: !data.error.trace_locations.as_slice().is_empty(),
            },
            LoreEvent::End(_) => Delivered::End,
            _ if self.ended => Delivered::AfterEnd,
            _ => return None,
        };
        self.ended |= delivered == Delivered::End;
        Some(delivered)
    }
}

/// What a call that failed with `code` delivers: one `Complete` carrying the code and the detail,
/// then `End`.
#[allow(dead_code)]
pub fn failed_with(code: i32) -> [Delivered; 2] {
    [
        Delivered::Complete {
            status: code,
            error_code: code,
            has_message: true,
            has_trace: true,
        },
        Delivered::End,
    ]
}
