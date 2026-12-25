use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use anyhow::Result;

use crate::tty::{InteractiveReply, InteractiveRequest};

pub(crate) type HostReply = Result<InteractiveReply>;
pub(crate) type SharedReply = Arc<(Mutex<Option<HostReply>>, Condvar)>;

fn reply_slot() -> SharedReply {
    Arc::new((Mutex::new(None), Condvar::new()))
}

fn complete(reply: &SharedReply, result: HostReply) {
    let (slot, wake) = &**reply;
    let mut slot = slot.lock().unwrap_or_else(|p| p.into_inner());
    if slot.is_some() {
        return;
    }
    *slot = Some(result);
    drop(slot);
    wake.notify_all();
}

#[derive(Clone)]
pub(crate) struct AsyncHostClient {
    requests: Sender<(u64, InteractiveRequest, SharedReply)>,
    next_id: Arc<std::sync::atomic::AtomicU64>,
    accepting: Arc<Mutex<bool>>,
    worker: Arc<Mutex<Option<thread::JoinHandle<()>>>>,
}

pub(crate) struct HostTicket {
    reply: SharedReply,
    id: u64,
}

impl HostTicket {
    pub(crate) fn take(&self) -> Option<HostReply> {
        self.reply
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }
}

pub(crate) fn immediate(reply: HostReply) -> Result<HostTicket> {
    Ok(HostTicket {
        reply: Arc::new((Mutex::new(Some(reply)), Condvar::new())),
        id: 0,
    })
}

impl AsyncHostClient {
    pub(crate) fn spawn_owned<T: Send + 'static, C: Send + 'static>(
        value: T,
        mut run: impl FnMut(&mut T, InteractiveRequest) -> HostReply + Send + 'static,
        prepare: impl FnOnce(&mut T) -> C + Send + 'static,
    ) -> (Self, thread::JoinHandle<(T, Option<anyhow::Error>)>) {
        let (requests, receiver) = mpsc::channel::<(u64, InteractiveRequest, SharedReply)>();
        let pending = Arc::new(Mutex::new(Vec::<SharedReply>::new()));
        let accepting = Arc::new(Mutex::new(true));
        let worker_accepting = Arc::clone(&accepting);
        let worker = thread::Builder::new()
            .name("codeness-interactive-host".to_owned())
            .spawn(move || {
                let mut value = value;
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _worker_context = prepare(&mut value);
                    while let Ok((_id, request, reply)) = receiver.recv() {
                        pending
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(reply.clone());
                        let result = run(&mut value, request);
                        complete(&reply, result);
                        pending
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .retain(|entry| !Arc::ptr_eq(entry, &reply));
                    }
                }));
                let failure = result.err().map(|payload| {
                    let message = payload
                        .downcast_ref::<&str>()
                        .copied()
                        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                        .unwrap_or("interactive host worker panicked");
                    for reply in pending.lock().unwrap_or_else(|p| p.into_inner()).drain(..) {
                        complete(
                            &reply,
                            Err(anyhow::anyhow!("interactive host worker failed: {message}")),
                        );
                    }
                    anyhow::anyhow!("interactive host worker failed: {message}")
                });
                stop_accepting_and_fail_queued(&worker_accepting, &receiver);
                (value, failure)
            })
            .expect("spawn interactive host worker");
        (
            Self {
                requests,
                next_id: Arc::new(std::sync::atomic::AtomicU64::new(1)),
                accepting,
                worker: Arc::new(Mutex::new(None)),
            },
            worker,
        )
    }

    pub(crate) fn spawn(
        mut run: impl FnMut(InteractiveRequest) -> HostReply + Send + 'static,
    ) -> Self {
        let (requests, receiver) = mpsc::channel::<(u64, InteractiveRequest, SharedReply)>();
        let pending = Arc::new(Mutex::new(Vec::<SharedReply>::new()));
        let accepting = Arc::new(Mutex::new(true));
        let worker_accepting = Arc::clone(&accepting);
        let worker = thread::Builder::new()
            .name("codeness-interactive-host".to_owned())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    while let Ok((_id, request, reply)) = receiver.recv() {
                        pending
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(reply.clone());
                        let result = run(request);
                        complete(&reply, result);
                        pending
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .retain(|entry| !Arc::ptr_eq(entry, &reply));
                    }
                }));
                if let Err(payload) = result {
                    let message = payload
                        .downcast_ref::<&str>()
                        .copied()
                        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                        .unwrap_or("interactive host worker panicked");
                    for reply in pending.lock().unwrap_or_else(|p| p.into_inner()).drain(..) {
                        complete(
                            &reply,
                            Err(anyhow::anyhow!("interactive host worker failed: {message}")),
                        );
                    }
                }
                stop_accepting_and_fail_queued(&worker_accepting, &receiver);
                for reply in pending.lock().unwrap_or_else(|p| p.into_inner()).drain(..) {
                    complete(&reply, Err(anyhow::anyhow!("interactive host stopped")));
                }
            })
            .expect("spawn interactive host worker");
        Self {
            requests,
            next_id: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            accepting,
            worker: Arc::new(Mutex::new(Some(worker))),
        }
    }

    pub(crate) fn submit(&self, request: InteractiveRequest) -> Result<HostTicket> {
        // Keep the acceptance check and send under one lock. When the worker
        // stops, it closes this gate before draining the receiver, so no sender
        // can enqueue a ticket after the final drain and leave it unresolved.
        let accepting = self.accepting.lock().unwrap_or_else(|p| p.into_inner());
        if !*accepting {
            anyhow::bail!("interactive host stopped");
        }
        let reply = reply_slot();
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.requests
            .send((id, request, Arc::clone(&reply)))
            .map_err(|_| anyhow::anyhow!("interactive host stopped"))?;
        drop(accepting);
        Ok(HostTicket { reply, id })
    }

    pub(crate) fn handle(&mut self, request: InteractiveRequest) -> HostReply {
        let ticket = self.submit(request)?;
        self.wait(&ticket)
    }

    pub(crate) fn wait(&self, ticket: &HostTicket) -> HostReply {
        let mut slot = ticket.reply.0.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(reply) = slot.take() {
                return reply;
            }
            let next = ticket.reply.1.wait(slot).unwrap_or_else(|p| p.into_inner());
            slot = next;
        }
    }
}

fn stop_accepting_and_fail_queued(
    accepting: &Mutex<bool>,
    receiver: &mpsc::Receiver<(u64, InteractiveRequest, SharedReply)>,
) {
    {
        let mut accepting = accepting.lock().unwrap_or_else(|p| p.into_inner());
        *accepting = false;
    }
    for (_, _, reply) in receiver.try_iter() {
        complete(
            &reply,
            Err(anyhow::anyhow!(
                "interactive host stopped before handling request"
            )),
        );
    }
}

impl Drop for AsyncHostClient {
    fn drop(&mut self) {
        if Arc::strong_count(&self.worker) != 1 {
            return;
        }
        let (sender, _receiver) = mpsc::channel();
        self.requests = sender;
        if let Some(worker) = self.worker.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tickets_keep_independent_replies_and_ids() {
        let client = AsyncHostClient::spawn(|request| {
            let text = match request {
                InteractiveRequest::Action(crate::slash::Action::Prompt(text)) => text,
                _ => String::new(),
            };
            std::thread::sleep(std::time::Duration::from_millis(if text == "slow" {
                30
            } else {
                0
            }));
            Ok(InteractiveReply::Mode(Some(if text == "slow" {
                crate::permissions::PermissionMode::Plan
            } else {
                crate::permissions::PermissionMode::Default
            })))
        });
        let first = client
            .submit(InteractiveRequest::Action(crate::slash::Action::Prompt(
                "slow".into(),
            )))
            .unwrap();
        let second = client
            .submit(InteractiveRequest::Action(crate::slash::Action::Prompt(
                "fast".into(),
            )))
            .unwrap();
        assert!(second.id() > first.id());
        assert!(first.take().is_none());
        assert!(client.wait(&second).is_ok());
        assert!(client.wait(&first).is_ok());
        assert!(first.take().is_none());
    }

    #[test]
    fn worker_shutdown_does_not_overwrite_a_completed_reply() {
        let client = AsyncHostClient::spawn(|_| Ok(InteractiveReply::Mode(None)));
        let ticket = client.submit(InteractiveRequest::LoadStatus).unwrap();
        assert_eq!(client.wait(&ticket).unwrap(), InteractiveReply::Mode(None));
        drop(client);
    }

    #[test]
    fn worker_panic_completes_pending_ticket_with_an_error() {
        let client = AsyncHostClient::spawn(|_| panic!("test panic"));
        let ticket = client.submit(InteractiveRequest::LoadStatus).unwrap();
        let error = client.wait(&ticket).unwrap_err();
        assert!(error.to_string().contains("test panic"), "{error}");
    }

    #[test]
    fn owned_worker_panic_is_a_reply_not_a_join_panic() {
        let (client, worker) =
            AsyncHostClient::spawn_owned((), |_, _| panic!("owned test panic"), |_| {});
        let ticket = client.submit(InteractiveRequest::LoadStatus).unwrap();
        let error = client.wait(&ticket).unwrap_err();
        assert!(error.to_string().contains("owned test panic"), "{error}");
        drop(client);
        worker.join().unwrap();
    }

    fn take_timeout(ticket: &HostTicket, timeout: std::time::Duration) -> Option<HostReply> {
        let (slot, wake) = &*ticket.reply;
        let slot = slot.lock().unwrap_or_else(|p| p.into_inner());
        let (mut slot, _) = wake
            .wait_timeout_while(slot, timeout, |reply| reply.is_none())
            .unwrap_or_else(|p| p.into_inner());
        slot.take()
    }

    #[test]
    fn worker_panic_completes_requests_already_queued_behind_it() {
        let (started_sender, started_receiver) = mpsc::channel();
        let (continue_sender, continue_receiver) = mpsc::channel();
        let client = AsyncHostClient::spawn(move |_| {
            started_sender.send(()).unwrap();
            continue_receiver.recv().unwrap();
            panic!("first request failed");
        });

        let first = client.submit(InteractiveRequest::LoadStatus).unwrap();
        started_receiver
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("worker did not start the first request");
        let queued = client.submit(InteractiveRequest::LoadStatus).unwrap();
        continue_sender.send(()).unwrap();

        let first_reply = take_timeout(&first, std::time::Duration::from_secs(2))
            .expect("active request ticket was stranded after worker panic");
        let queued_reply = take_timeout(&queued, std::time::Duration::from_secs(2))
            .expect("queued request ticket was stranded after worker panic");
        assert!(first_reply.is_err());
        assert!(queued_reply.is_err());
        assert!(client.submit(InteractiveRequest::LoadStatus).is_err());
    }

    #[test]
    fn queued_reply_is_not_lost_when_request_sender_closes() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let client = AsyncHostClient::spawn(move |_| {
            let _ = receiver.recv();
            Ok(InteractiveReply::Mode(None))
        });
        let ticket = client.submit(InteractiveRequest::LoadStatus).unwrap();
        sender.send(()).unwrap();
        assert_eq!(client.wait(&ticket).unwrap(), InteractiveReply::Mode(None));
    }
}
