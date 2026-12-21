//! Connecting and asking the user for a password or code. Only closing ends this: a new source
//! while the user types only changes what is shown afterwards.

use super::{OnDrop, Prompt, Session, Waited, cancelled, failure};
use farscreen_core::{
    ConnectionEvent, Opened, ReceiverConnection, ReceiverDriver, Result, StoredCredential, within,
};
use farscreen_model::{AuthPromptKind, ErrorCode, Receiver, ReceiverAuth};
use std::rc::Rc;
use tokio::sync::oneshot;

impl Session {
    /// A connection to the receiver, after asking for a password or code if needed.
    pub(super) async fn open(
        self: Rc<Self>,
    ) -> Result<Opened<dyn ReceiverConnection, ConnectionEvent>> {
        let Some(receiver) = self.receiver() else {
            let text = "The receiver is no longer available.";
            return Err(failure(ErrorCode::Unreachable, text));
        };
        if receiver.auth == ReceiverAuth::Unsupported {
            let text = receiver.note.clone().unwrap_or_else(|| {
                format!(
                    "{} only accepts devices of its own manufacturer.",
                    receiver.name
                )
            });
            return Err(failure(ErrorCode::Unsupported, text));
        }
        let driver = self.svc.drivers.get(receiver.family).clone();
        let mut credential = self.svc.base.store.credential(&receiver.id);
        let mut unsaved = false;
        loop {
            let name = receiver.name.clone();
            let connecting = driver.connect(receiver.clone(), credential.clone());
            let opened = within(self.svc.timeouts.connect, connecting, || {
                failure(ErrorCode::Unreachable, format!("{name} did not answer."))
            })
            .await;
            match opened {
                Ok(opened) => {
                    if unsaved {
                        self.save_credential(credential);
                    }
                    return Ok(opened);
                }
                Err(error)
                    if matches!(error.code, ErrorCode::AuthRequired | ErrorCode::AuthFailed) =>
                {
                    let problem =
                        (error.code == ErrorCode::AuthFailed).then(|| error.message.clone());
                    let known = credential.take();
                    let asked = self
                        .authenticate(&receiver, &*driver, known, problem)
                        .await?;
                    credential = Some(asked);
                    unsaved = true;
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn save_credential(&self, credential: Option<StoredCredential>) {
        self.svc
            .base
            .store
            .set_credential(&self.receiver_id, credential);
        self.svc.registry.refresh_paired(&self.receiver_id);
    }

    async fn authenticate(
        &self,
        receiver: &Receiver,
        driver: &dyn ReceiverDriver,
        credential: Option<StoredCredential>,
        mut problem: Option<String>,
    ) -> Result<StoredCredential> {
        let known = credential.unwrap_or_default();
        if receiver.auth != ReceiverAuth::Pin {
            let password = self.ask(AuthPromptKind::Password, problem).await?;
            return Ok(StoredCredential {
                password: Some(password),
                ..known
            });
        }
        let limit = self.svc.timeouts.connect;
        loop {
            // Every attempt needs a new flow: receivers show a new code after a wrong one.
            let name = receiver.name.clone();
            let flow = within(limit, driver.begin_pairing(receiver.clone()), || {
                failure(
                    ErrorCode::Unreachable,
                    format!("{name} did not show a code."),
                )
            })
            .await?;
            let pin = self.ask(AuthPromptKind::Pin, problem.take()).await?;
            let submitted = flow.submit(pin.trim().to_owned());
            let paired = within(limit, submitted, || {
                failure(ErrorCode::Unreachable, format!("{name} did not answer."))
            })
            .await;
            match paired {
                Ok(paired) => {
                    let merged = StoredCredential {
                        password: paired.password.or(known.password),
                        pairing: paired.pairing.or(known.pairing),
                    };
                    // Pairing is valid from now on, even if the connection that follows fails.
                    self.save_credential(Some(merged.clone()));
                    return Ok(merged);
                }
                Err(error) if error.code == ErrorCode::AuthFailed => problem = Some(error.message),
                Err(error) => return Err(error),
            }
        }
    }

    /// Shows the question to the user and waits for the answer. Declining ends with `Cancelled`.
    async fn ask(&self, kind: AuthPromptKind, problem: Option<String>) -> Result<String> {
        let (answer, answered) = oneshot::channel();
        let order = self.svc.next_number();
        let waiters = {
            let mut st = self.st.borrow_mut();
            st.prompt = Some(Prompt {
                kind,
                error: problem,
                order,
                answer,
            });
            st.prompted = Some(kind);
            st.code = Some(ErrorCode::AuthRequired);
            let (now, later) = std::mem::take(&mut st.waiters)
                .into_iter()
                .partition::<Vec<_>, _>(|w| w.at_prompt);
            st.waiters = later;
            now
        };
        for waiter in waiters {
            let _ = waiter.reply.send(Waited::Prompted(kind));
        }
        self.changed();
        // The question goes away with the attempt, when the session closes for example.
        let withdraw = OnDrop(Some(|| {
            let mut st = self.st.borrow_mut();
            if st.prompt.as_ref().is_some_and(|p| p.order == order) {
                st.prompt = None;
                st.prompted = None;
            }
        }));
        let secret = answered.await.map_err(|_| cancelled());
        withdraw.disarm();
        self.st.borrow_mut().code = None;
        secret
    }
}
