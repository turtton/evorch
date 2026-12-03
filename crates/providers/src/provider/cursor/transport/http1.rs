//! RunSSE receives on one request; a single owned writer serializes unary BidiAppend requests.
use super::super::{connections::ObservedHttp, rpc, status_error};
use super::{
    Proto,
    outbound::{Outbound, Pending},
    run_rpc, wire,
};
use crate::{ProviderError, http::map_request_error, observe::CursorTelemetry};
use event_bus::CursorHttpVersion;
use std::time::Duration;
use tokio::sync::mpsc;

const APPEND_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) async fn start(
    http: ObservedHttp,
    base_url: String,
    token: String,
    first: Proto,
    telemetry: &CursorTelemetry,
) -> Result<(reqwest::Response, Outbound), ProviderError> {
    let request_id = uuid::Uuid::new_v4().to_string();
    let run_request = run_rpc(
        &http.client,
        &base_url,
        &token,
        "/agent.v1.AgentService/RunSSE",
        &request_id,
    )
    .body(wire::frame(&Proto::new().string(1, &request_id).0));
    let connections = http.connections.clone();
    let writer = Writer {
        http,
        base_url,
        token,
        request_id,
        telemetry: telemetry.clone(),
    };
    let mut outbound = Outbound::spawn(telemetry.clone(), |queue| writer.run(first, queue));
    // Some servers need the opening append before returning headers, but its
    // successful ACK is not a prerequisite to begin reading the response.
    let response = tokio::select! {
        biased;
        error = outbound.failure() => return Err(error),
        result = run_request.send() => result.map_err(map_request_error)?,
    };
    telemetry.note_run_response(
        http_version(response.version()),
        connections.note_response(&response),
    );
    if !response.status().is_success() {
        return Err(status_error(
            response.status().as_u16(),
            "Cursor RunSSE failed",
        ));
    }
    Ok((response, outbound))
}

struct Writer {
    http: ObservedHttp,
    base_url: String,
    token: String,
    request_id: String,
    telemetry: CursorTelemetry,
}

impl Writer {
    async fn run(
        self,
        first: Proto,
        mut queue: mpsc::Receiver<Pending>,
    ) -> Result<(), ProviderError> {
        self.append(0, first).await?;
        let mut sequence = 1;
        while let Some(pending) = queue.recv().await {
            match pending {
                Pending::Reply(message, receipt) => {
                    self.append(sequence, message).await?;
                    if let Some(ack) = receipt {
                        let _ = ack.send(());
                    }
                }
                Pending::Heartbeat(_permit) => {
                    self.append(sequence, Proto::new().message(7, Proto::new()))
                        .await?;
                }
            }
            sequence += 1;
        }
        Ok(())
    }

    async fn append(&self, sequence: u64, message: Proto) -> Result<(), ProviderError> {
        let body = Proto::new()
            .message(2, Proto::new().string(1, &self.request_id))
            .integer(3, sequence)
            .bytes(4, message.0);
        let request = rpc(
            &self.http.client,
            &self.base_url,
            &self.token,
            "/aiserver.v1.BidiService/BidiAppend",
            "application/proto",
        )
        .header("x-request-id", &self.request_id)
        .timeout(APPEND_TIMEOUT)
        .body(body.0);
        let timer = self.telemetry.begin_append();
        let response = request.send().await;
        timer.finish();
        let response = response.map_err(map_request_error)?;
        self.http.connections.note_response(&response);
        if !response.status().is_success() {
            return Err(status_error(
                response.status().as_u16(),
                "Cursor BidiAppend failed",
            ));
        }
        Ok(())
    }
}

fn http_version(version: reqwest::Version) -> Option<CursorHttpVersion> {
    match version {
        reqwest::Version::HTTP_09 => Some(CursorHttpVersion::Http09),
        reqwest::Version::HTTP_10 => Some(CursorHttpVersion::Http10),
        reqwest::Version::HTTP_11 => Some(CursorHttpVersion::Http11),
        reqwest::Version::HTTP_2 => Some(CursorHttpVersion::Http2),
        reqwest::Version::HTTP_3 => Some(CursorHttpVersion::Http3),
        _ => None,
    }
}
