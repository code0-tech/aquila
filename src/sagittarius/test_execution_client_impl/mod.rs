//! Client for Sagittarius' `test` execution stream.
//!
//! Why is Aquila a client here when Sagittarius wants a result *from*
//! Aquila? In some deployments Sagittarius can't open a connection to
//! Aquila, so Aquila dials out and sends a `Logon` request first —
//! establishing the connection from Aquila's side even though Sagittarius
//! is the one issuing execution requests on it.
//!
//! - [`response_sender`] owns the outgoing half of the stream and is shared
//!   with every task that needs to report an execution result.
//! - [`flow_id_cache`] backs the piece of that sender that recovers a
//!   result's `flow_id` when a runtime doesn't echo it.

mod flow_id_cache;
mod response_sender;
mod result_trim;

pub use response_sender::SagittariusExecutionResponseSender;

use std::sync::Arc;

use futures::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::Channel;
use tonic::{Extensions, Request};
use tucana::sagittarius_gateway::execution_logon_request::Data;
use tucana::sagittarius_gateway::execution_service_client::ExecutionServiceClient;
use tucana::sagittarius_gateway::{ExecutionLogonRequest, Logon};
use tucana::shared::{ExecutionFlow, ValidationFlow};

use crate::{authorization::authorization::get_authentication_metadata, flow, validation};

async fn select_validation_flow(
    flow_id: i64,
    sent_flow: Option<ValidationFlow>,
    stored_flow: impl Future<Output = Option<ValidationFlow>>,
) -> Option<ValidationFlow> {
    if let Some(flow) = sent_flow {
        if flow.flow_id == flow_id {
            return Some(flow);
        }
        log::warn!(
            "Ignoring mismatched flow in Sagittarius execution request flow_id={} sent_flow_id={}",
            flow_id,
            flow.flow_id
        );
    }

    stored_flow.await
}

pub struct SagittariusTestExecutionServiceClient {
    nats_client: async_nats::Client,
    store: Arc<async_nats::jetstream::kv::Store>,
    client: ExecutionServiceClient<Channel>,
    token: String,
    response_sender: SagittariusExecutionResponseSender,
}

impl SagittariusTestExecutionServiceClient {
    pub fn new(
        nats_client: async_nats::Client,
        store: Arc<async_nats::jetstream::kv::Store>,
        channel: Channel,
        token: String,
        response_sender: SagittariusExecutionResponseSender,
    ) -> Self {
        let client = ExecutionServiceClient::new(channel);
        Self {
            nats_client,
            store,
            client,
            token,
            response_sender,
        }
    }

    /// Opens the Sagittarius execution stream and services it until it ends.
    ///
    /// The stream's outgoing half is driven by an mpsc channel rather than a
    /// plain async generator so that [`SagittariusExecutionResponseSender`]
    /// can push execution results onto it from other tasks while this loop
    /// is busy reading incoming requests.
    pub async fn logon(&mut self) {
        let (tx, rx) = tokio::sync::mpsc::channel::<ExecutionLogonRequest>(10000);
        let logon = ExecutionLogonRequest {
            data: Some(Data::Logon(Logon {})),
        };

        self.response_sender.attach(tx.clone()).await;

        log::debug!("Queueing Sagittarius execution stream logon before opening stream");
        if let Err(err) = tx.send(logon).await {
            log::error!(
                "Failed to queue Sagittarius execution stream logon reason=channel_closed error={:?}",
                err
            );
            self.response_sender.clear().await;
            return;
        }
        log::info!("Sagittarius execution stream logon queued");

        let ack = ReceiverStream::new(rx);
        let request = Request::from_parts(
            get_authentication_metadata(&self.token),
            Extensions::new(),
            ack,
        );

        log::debug!("Opening Sagittarius execution stream");
        let mut test_execution_stream = match self.client.update(request).await {
            Ok(response) => {
                log::info!("Sagittarius execution stream established");
                response.into_inner()
            }
            Err(error) => {
                log::error!(
                    "Failed to establish Sagittarius execution stream code={} message={}",
                    error.code(),
                    error.message()
                );
                self.response_sender.clear().await;
                return;
            }
        };

        while let Some(next) = test_execution_stream.next().await {
            match next {
                Ok(test_execution_request) => {
                    if let Some(request) = test_execution_request.request {
                        log::info!(
                            "Received Sagittarius execution request requested_execution_id={} flow_id={} has_body={}",
                            request.execution_identifier,
                            request.flow_id,
                            request.body.is_some()
                        );
                        let Some(validation_flow) = select_validation_flow(
                            request.flow_id,
                            request.flow,
                            flow::load_validation_flow_by_id(&self.store, request.flow_id),
                        )
                        .await
                        else {
                            continue;
                        };

                        if let Some(reason) = flow::flow_disable_reason(&validation_flow) {
                            log::warn!(
                                "Rejecting Sagittarius execution request for a disabled flow requested_execution_id={} flow_id={} reason={}",
                                request.execution_identifier,
                                request.flow_id,
                                reason
                            );

                            let execution_id = if request.execution_identifier.is_empty() {
                                uuid::Uuid::new_v4().to_string()
                            } else {
                                request.execution_identifier.clone()
                            };

                            let rejection = validation::disabled_flow_rejection_result(
                                execution_id,
                                request.flow_id,
                                reason,
                            );

                            if let Err(status) =
                                self.response_sender.send_execution_result(rejection).await
                            {
                                log::error!(
                                    "Failed to send disabled flow rejection result flow_id={} error={:?}",
                                    request.flow_id,
                                    status
                                );
                            }

                            continue;
                        }

                        let schema = validation_flow.output_schema;
                        if let Err(err) =
                            validation::validate_body_against_schema(schema, request.body.as_ref())
                        {
                            log::warn!(
                                "Rejecting Sagittarius execution request due to input schema validation failure requested_execution_id={} flow_id={} error={}",
                                request.execution_identifier,
                                request.flow_id,
                                err
                            );

                            let execution_id = if request.execution_identifier.is_empty() {
                                uuid::Uuid::new_v4().to_string()
                            } else {
                                request.execution_identifier.clone()
                            };

                            let rejection =
                                validation::rejection_result(execution_id, request.flow_id, &err);

                            if let Err(status) =
                                self.response_sender.send_execution_result(rejection).await
                            {
                                log::error!(
                                    "Failed to send input schema validation rejection result flow_id={} error={:?}",
                                    request.flow_id,
                                    status
                                );
                            }

                            continue;
                        }

                        let execution_id = if request.execution_identifier.is_empty() {
                            uuid::Uuid::new_v4().to_string()
                        } else {
                            request.execution_identifier.clone()
                        };
                        let generated_execution_id = request.execution_identifier.is_empty();

                        let execution_flow = ExecutionFlow {
                            flow_id: request.flow_id,
                            input_value: request.body,
                            starting_node_id: validation_flow.starting_node_id,
                            node_functions: validation_flow.node_functions,
                            project_id: validation_flow.project_id,
                        };

                        self.response_sender
                            .remember_execution_flow(&execution_id, execution_flow.flow_id)
                            .await;

                        log::debug!(
                            "Publishing execution request to NATS execution_id={} flow_id={} generated_execution_id={}",
                            execution_id,
                            execution_flow.flow_id,
                            generated_execution_id
                        );
                        // Test executions are always sampled: the user started
                        // them to inspect the full result.
                        match flow::dispatch_execution(
                            &self.nats_client,
                            &execution_id,
                            &execution_flow,
                            true,
                        )
                        .await
                        {
                            Ok(_) => {
                                log::info!(
                                    "Published execution request to NATS execution_id={} flow_id={}",
                                    execution_id,
                                    execution_flow.flow_id
                                );
                            }
                            Err(err) => {
                                log::error!(
                                    "Failed to publish execution request execution_id={} flow_id={} error={:?}",
                                    execution_id,
                                    execution_flow.flow_id,
                                    err
                                );
                                self.response_sender
                                    .forget_execution_flow(&execution_id)
                                    .await;
                            }
                        }
                    } else {
                        log::warn!("Received empty Sagittarius execution stream message");
                    }
                }
                Err(status) => {
                    log::error!(
                        "Test execution stream error code={} message={}",
                        status.code(),
                        status.message()
                    );
                    break;
                }
            }
        }

        log::warn!("Sagittarius execution stream ended");
        self.response_sender.clear().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flow(flow_id: i64) -> ValidationFlow {
        ValidationFlow {
            flow_id,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn prefers_sent_flow_without_reading_store() {
        let selected =
            select_validation_flow(1, Some(flow(1)), async { panic!("unexpected store read") })
                .await;

        assert_eq!(selected, Some(flow(1)));
    }

    #[tokio::test]
    async fn mismatched_flow_id_falls_back_to_store() {
        let selected = select_validation_flow(1, Some(flow(2)), async { Some(flow(1)) }).await;

        assert_eq!(selected, Some(flow(1)));
    }

    #[tokio::test]
    async fn absent_flow_falls_back_to_store() {
        let selected = select_validation_flow(1, None, async { Some(flow(1)) }).await;

        assert_eq!(selected, Some(flow(1)));
    }
}
