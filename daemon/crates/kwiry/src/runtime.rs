use tokio::sync::{mpsc, oneshot};

use kwiry_core::{Config, IndexManager, ReconcileReport, ReconcileScope, Result, SearchRuntime};

#[derive(Clone)]
pub(crate) struct ManagerHandle {
    sender: mpsc::Sender<ManagerCommand>,
    runtime: SearchRuntime,
}

impl ManagerHandle {
    pub(crate) fn mark_resources_dirty(&self, config: &Config, scope: &ReconcileScope) {
        if let Err(error) = self.runtime.mark_resources_dirty(config, scope) {
            tracing::error!(%error, "could not record resource freshness");
        }
    }

    pub(crate) fn update_openclast_registrations(&self, config: &Config) {
        if config.server.profile == kwiry_core::HostProfile::OpenClast {
            self.runtime.set_openclast_registrations(config);
        }
    }

    pub(crate) async fn reconcile_scoped(
        &self,
        config: Config,
        scope: ReconcileScope,
    ) -> Result<ReconcileReport> {
        let (reply, response) = oneshot::channel();
        self.sender
            .send(ManagerCommand::Reconcile {
                config: Box::new(config),
                scope,
                reply,
            })
            .await
            .map_err(|_| kwiry_core::Error::State("index manager stopped".to_owned()))?;
        response
            .await
            .map_err(|_| kwiry_core::Error::State("index manager dropped response".to_owned()))?
    }

    pub(crate) async fn reconcile_current(&self, scope: ReconcileScope) -> Result<ReconcileReport> {
        let (reply, response) = oneshot::channel();
        self.sender
            .send(ManagerCommand::ReconcileCurrent { scope, reply })
            .await
            .map_err(|_| kwiry_core::Error::State("index manager stopped".to_owned()))?;
        response
            .await
            .map_err(|_| kwiry_core::Error::State("index manager dropped response".to_owned()))?
    }

    #[cfg(test)]
    pub(crate) async fn pause_for_test(&self) -> oneshot::Sender<()> {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        self.sender
            .send(ManagerCommand::Pause {
                entered: entered_tx,
                resume: resume_rx,
            })
            .await
            .expect("index manager stopped");
        entered_rx.await.expect("index manager paused");
        resume_tx
    }

    #[cfg(test)]
    pub(crate) async fn fail_next_reconcile_for_test(&self) {
        self.sender
            .send(ManagerCommand::FailNextReconcile)
            .await
            .expect("index manager stopped");
    }

    pub(crate) async fn shutdown(&self) -> Result<()> {
        let (reply, response) = oneshot::channel();
        self.sender
            .send(ManagerCommand::Shutdown { reply })
            .await
            .map_err(|_| kwiry_core::Error::State("index manager stopped".to_owned()))?;
        response
            .await
            .map_err(|_| kwiry_core::Error::State("index manager dropped response".to_owned()))?
    }
}

enum ManagerCommand {
    Reconcile {
        config: Box<Config>,
        scope: ReconcileScope,
        reply: oneshot::Sender<Result<ReconcileReport>>,
    },
    ReconcileCurrent {
        scope: ReconcileScope,
        reply: oneshot::Sender<Result<ReconcileReport>>,
    },
    #[cfg(test)]
    Pause {
        entered: oneshot::Sender<()>,
        resume: oneshot::Receiver<()>,
    },
    #[cfg(test)]
    FailNextReconcile,
    Shutdown {
        reply: oneshot::Sender<Result<()>>,
    },
}

pub(crate) fn spawn_manager(
    mut manager: IndexManager,
    runtime: SearchRuntime,
) -> (ManagerHandle, tokio::task::JoinHandle<()>) {
    let (sender, mut receiver) = mpsc::channel(16);
    let task = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        let mut fail_next_reconcile = false;
        while let Some(command) = receiver.blocking_recv() {
            match command {
                ManagerCommand::Reconcile {
                    config,
                    scope,
                    reply,
                } => {
                    #[cfg(test)]
                    if std::mem::take(&mut fail_next_reconcile) {
                        let _ = reply.send(Err(kwiry_core::Error::State(
                            "simulated reconcile failure".to_owned(),
                        )));
                        continue;
                    }
                    let _ = reply.send(manager.reconcile_scoped(*config, &scope));
                }
                ManagerCommand::ReconcileCurrent { scope, reply } => {
                    #[cfg(test)]
                    if std::mem::take(&mut fail_next_reconcile) {
                        let _ = reply.send(Err(kwiry_core::Error::State(
                            "simulated reconcile failure".to_owned(),
                        )));
                        continue;
                    }
                    let config = manager.config().clone();
                    let _ = reply.send(manager.reconcile_scoped(config, &scope));
                }
                #[cfg(test)]
                ManagerCommand::Pause { entered, resume } => {
                    let _ = entered.send(());
                    let _ = resume.blocking_recv();
                }
                #[cfg(test)]
                ManagerCommand::FailNextReconcile => {
                    fail_next_reconcile = true;
                }
                ManagerCommand::Shutdown { reply } => {
                    let _ = reply.send(manager.shutdown());
                    break;
                }
            }
        }
    });
    (ManagerHandle { sender, runtime }, task)
}
