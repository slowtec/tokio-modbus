// SPDX-FileCopyrightText: Copyright (c) 2017-2026 slowtec GmbH <post@slowtec.de>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::io;

use futures_util::{SinkExt as _, StreamExt as _};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::Framed;

use crate::{
    ExceptionResponse, ProtocolError, Request, Response, Result, codec,
    frame::{
        RequestPdu, ResponsePdu,
        tcp::{Header, RequestAdu, ResponseAdu, TransactionId, UnitId},
    },
    service::verify_response_header,
    slave::*,
};

use super::disconnect;

const INITIAL_TRANSACTION_ID: TransactionId = 0;

#[derive(Debug)]
struct TransactionIdGenerator {
    next_transaction_id: TransactionId,
}

impl TransactionIdGenerator {
    const fn new() -> Self {
        Self {
            next_transaction_id: INITIAL_TRANSACTION_ID,
        }
    }

    fn next(&mut self) -> TransactionId {
        let next_transaction_id = self.next_transaction_id;
        self.next_transaction_id = next_transaction_id.wrapping_add(1);
        next_transaction_id
    }
}

/// Half of the transaction id space: a response that is at most this many
/// requests behind the current one is a late reply to an earlier request.
const MAX_STALE_TRANSACTION_ID_DISTANCE: TransactionId = TransactionId::MAX / 2;

/// Whether `response` is the transaction id of an earlier request than `request`.
///
/// Transaction ids are assigned in increasing order and wrap around.
/// `earlier_requests` is the number of requests that were sent on the
/// connection before `request`: an id that is further behind has never
/// been used and does not belong to an earlier request.
const fn is_stale_transaction_id(
    request: TransactionId,
    response: TransactionId,
    earlier_requests: TransactionId,
) -> bool {
    let max_distance = if earlier_requests < MAX_STALE_TRANSACTION_ID_DISTANCE {
        earlier_requests
    } else {
        MAX_STALE_TRANSACTION_ID_DISTANCE
    };
    let distance = request.wrapping_sub(response);
    distance != 0 && distance <= max_distance
}

/// Modbus TCP client
#[derive(Debug)]
pub(crate) struct Client<T> {
    framed: Option<Framed<T, codec::tcp::ClientCodec>>,
    transaction_id_generator: TransactionIdGenerator,
    /// The number of requests sent so far, saturating.
    requests_sent: TransactionId,
    unit_id: UnitId,
}

impl<T> Client<T>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    pub(crate) fn new(transport: T, slave: Slave) -> Self {
        let framed = Framed::new(transport, codec::tcp::ClientCodec::new());
        let transaction_id_generator = TransactionIdGenerator::new();
        let unit_id: UnitId = slave.into();
        Self {
            framed: Some(framed),
            transaction_id_generator,
            requests_sent: 0,
            unit_id,
        }
    }

    fn next_request_hdr(&mut self, unit_id: UnitId) -> Header {
        let transaction_id = self.transaction_id_generator.next();
        Header {
            transaction_id,
            unit_id,
        }
    }

    fn next_request_adu<'a, R>(&mut self, req: R) -> RequestAdu<'a>
    where
        R: Into<RequestPdu<'a>>,
    {
        RequestAdu {
            hdr: self.next_request_hdr(self.unit_id),
            pdu: req.into(),
        }
    }

    fn framed(&mut self) -> io::Result<&mut Framed<T, codec::tcp::ClientCodec>> {
        let Some(framed) = &mut self.framed else {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "disconnected"));
        };
        Ok(framed)
    }

    pub(crate) async fn call(&mut self, req: Request<'_>) -> Result<Response> {
        log::debug!("Call {req:?}");

        let req_function_code = req.function_code();
        let req_adu = self.next_request_adu(req);
        let req_hdr = req_adu.hdr;
        let earlier_requests = self.requests_sent;
        self.requests_sent = earlier_requests.saturating_add(1);

        let framed = self.framed()?;

        // The read buffer is kept as it is: it may hold the first part of a
        // response to an earlier request that the caller gave up on. The
        // remaining bytes will follow, and the complete frame is recognized
        // and discarded below. Clearing the buffer would cut that frame in
        // two and leave the stream out of sync.
        framed.send(req_adu).await?;

        let (res_hdr, result) = loop {
            let res_adu = match framed.next().await {
                Some(Ok(res_adu)) => res_adu,
                Some(Err(err)) => {
                    // The decoder does not consume what it cannot decode, so
                    // these bytes would fail every following request, too.
                    // Start over with an empty read buffer.
                    if let Some(framed) = self.framed.take() {
                        let mut parts = framed.into_parts();
                        parts.read_buf.clear();
                        self.framed = Some(Framed::from_parts(parts));
                    }
                    return Err(err.into());
                }
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "connection closed by remote",
                    )
                    .into());
                }
            };
            let ResponseAdu {
                hdr: res_hdr,
                pdu: res_pdu,
            } = res_adu;
            // A reply to an earlier request, e.g. one that the caller gave up
            // on after a timeout, or a reply that the server sent twice. It
            // must not be mistaken for the reply to this request.
            if is_stale_transaction_id(
                req_hdr.transaction_id,
                res_hdr.transaction_id,
                earlier_requests,
            ) {
                log::warn!(
                    "Discarding stale response: expected/request = {req_hdr:?}, actual/response = {res_hdr:?}"
                );
                continue;
            }
            let ResponsePdu(result) = res_pdu;
            break (res_hdr, result);
        };

        // Match headers of request and response.
        if let Err(message) = verify_response_header(&req_hdr, &res_hdr) {
            return Err(ProtocolError::HeaderMismatch { message, result }.into());
        }

        // Match function codes of request and response.
        let rsp_function_code = match &result {
            Ok(response) => response.function_code(),
            Err(ExceptionResponse { function, .. }) => *function,
        };
        if req_function_code != rsp_function_code {
            return Err(ProtocolError::FunctionCodeMismatch {
                request: req_function_code,
                result,
            }
            .into());
        }

        Ok(result.map_err(
            |ExceptionResponse {
                 function: _,
                 exception,
             }| exception,
        ))
    }

    async fn disconnect(&mut self) -> io::Result<()> {
        let Some(framed) = self.framed.take() else {
            // Already disconnected.
            return Ok(());
        };
        disconnect(framed).await
    }
}

impl<T> SlaveContext for Client<T> {
    fn set_slave(&mut self, slave: Slave) {
        self.unit_id = slave.into();
    }
}

#[async_trait::async_trait]
impl<T> crate::client::Client for Client<T>
where
    T: AsyncRead + AsyncWrite + Send + Unpin,
{
    async fn call(&mut self, req: Request<'_>) -> Result<Response> {
        self.call(req).await
    }

    async fn disconnect(&mut self) -> io::Result<()> {
        self.disconnect().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_same_headers() {
        // Given
        let req_hdr = Header {
            unit_id: 0,
            transaction_id: 42,
        };
        let rsp_hdr = Header {
            unit_id: 0,
            transaction_id: 42,
        };

        // When
        let result = verify_response_header(&req_hdr, &rsp_hdr);

        // Then
        assert!(result.is_ok());
    }

    #[test]
    fn invalid_validate_not_same_unit_id() {
        // Given
        let req_hdr = Header {
            unit_id: 0,
            transaction_id: 42,
        };
        let rsp_hdr = Header {
            unit_id: 5,
            transaction_id: 42,
        };

        // When
        let result = verify_response_header(&req_hdr, &rsp_hdr);

        // Then
        assert!(result.is_err());
    }

    #[test]
    fn invalid_validate_not_same_transaction_id() {
        // Given
        let req_hdr = Header {
            unit_id: 0,
            transaction_id: 42,
        };
        let rsp_hdr = Header {
            unit_id: 0,
            transaction_id: 86,
        };

        // When
        let result = verify_response_header(&req_hdr, &rsp_hdr);

        // Then
        assert!(result.is_err());
    }

    #[test]
    fn stale_transaction_ids() {
        const MAX: TransactionId = TransactionId::MAX;
        const WINDOW: TransactionId = MAX_STALE_TRANSACTION_ID_DISTANCE;

        assert!(!is_stale_transaction_id(42, 42, MAX));
        assert!(is_stale_transaction_id(42, 41, MAX));
        assert!(is_stale_transaction_id(42, 0, MAX));
        // Wrapped around.
        assert!(is_stale_transaction_id(1, MAX, MAX));
        assert!(is_stale_transaction_id(0, MAX - 100, MAX));
        // Ahead of the request: never sent, so not a late reply.
        assert!(!is_stale_transaction_id(42, 43, MAX));
        assert!(!is_stale_transaction_id(MAX, 0, MAX));
        // The window ends at half of the id space.
        assert_eq!(WINDOW, 32767);
        assert!(is_stale_transaction_id(WINDOW, 0, MAX));
        assert!(!is_stale_transaction_id(WINDOW + 1, 0, MAX));
        // Only ids of requests that have been sent on this connection.
        assert!(!is_stale_transaction_id(0, MAX, 0));
        assert!(is_stale_transaction_id(2, 0, 2));
        assert!(!is_stale_transaction_id(2, MAX, 2));
    }

    /// An MBAP frame with a "read holding registers" response for one register.
    fn read_holding_registers_response(transaction_id: TransactionId, word: u16) -> Vec<u8> {
        let mut frame = Vec::new();
        frame.extend_from_slice(&transaction_id.to_be_bytes());
        frame.extend_from_slice(&[0x00, 0x00, 0x00, 0x05, 0x01, 0x03, 0x02]);
        frame.extend_from_slice(&word.to_be_bytes());
        frame
    }

    /// Reads a "read holding registers" request and returns its transaction id.
    async fn read_request<S: tokio::io::AsyncRead + Unpin>(server: &mut S) -> TransactionId {
        use tokio::io::AsyncReadExt as _;
        // MBAP header (7 bytes) + function code + address + quantity
        let mut request = [0; 12];
        server.read_exact(&mut request).await.unwrap();
        TransactionId::from_be_bytes([request[0], request[1]])
    }

    #[tokio::test]
    async fn discard_late_response_to_an_earlier_request() {
        use tokio::io::AsyncWriteExt as _;

        let (transport, mut server) = tokio::io::duplex(256);
        let mut client = Client::new(transport, Slave(1));

        // The caller gives up on the first request before the server responds.
        let abandoned = tokio::time::timeout(
            std::time::Duration::from_millis(10),
            client.call(Request::ReadHoldingRegisters(0, 1)),
        )
        .await;
        assert!(abandoned.is_err());
        read_request(&mut server).await;

        let serve = async {
            read_request(&mut server).await;
            // The late response to the first request arrives after the second
            // request has been sent, followed by the actual response.
            server
                .write_all(&read_holding_registers_response(0, 0x1111))
                .await
                .unwrap();
            server
                .write_all(&read_holding_registers_response(1, 0x2222))
                .await
                .unwrap();
        };
        let (response, ()) = tokio::join!(client.call(Request::ReadHoldingRegisters(7, 1)), serve);

        assert_eq!(
            response.unwrap().unwrap(),
            Response::ReadHoldingRegisters(vec![0x2222])
        );
    }

    #[tokio::test]
    async fn discard_late_response_that_was_received_in_part() {
        use tokio::io::AsyncWriteExt as _;

        let (transport, mut server) = tokio::io::duplex(256);
        let mut client = Client::new(transport, Slave(1));

        let late_response = read_holding_registers_response(0, 0x1111);
        let (first_part, second_part) = late_response.split_at(6);

        // The caller gives up on the first request after only a part of the
        // response has been received.
        let serve = async {
            read_request(&mut server).await;
            server.write_all(first_part).await.unwrap();
        };
        let (abandoned, ()) = tokio::join!(
            tokio::time::timeout(
                std::time::Duration::from_millis(50),
                client.call(Request::ReadHoldingRegisters(0, 1)),
            ),
            serve
        );
        assert!(abandoned.is_err());
        assert_eq!(
            client.framed.as_ref().unwrap().read_buffer().len(),
            first_part.len()
        );

        let serve = async {
            read_request(&mut server).await;
            server.write_all(second_part).await.unwrap();
            server
                .write_all(&read_holding_registers_response(1, 0x2222))
                .await
                .unwrap();
        };
        let (response, ()) = tokio::join!(
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                client.call(Request::ReadHoldingRegisters(7, 1)),
            ),
            serve
        );

        assert_eq!(
            response.unwrap().unwrap().unwrap(),
            Response::ReadHoldingRegisters(vec![0x2222])
        );
    }

    #[tokio::test]
    async fn discard_duplicate_response() {
        use tokio::io::AsyncWriteExt as _;

        let (transport, mut server) = tokio::io::duplex(256);
        let mut client = Client::new(transport, Slave(1));

        let serve = async {
            read_request(&mut server).await;
            server
                .write_all(&read_holding_registers_response(0, 0x1111))
                .await
                .unwrap();
            read_request(&mut server).await;
            // The server repeats the first response before sending the second.
            server
                .write_all(&read_holding_registers_response(0, 0x1111))
                .await
                .unwrap();
            server
                .write_all(&read_holding_registers_response(1, 0x2222))
                .await
                .unwrap();
        };
        let exchange = async {
            let first = client.call(Request::ReadHoldingRegisters(0, 1)).await;
            let second = client.call(Request::ReadHoldingRegisters(7, 1)).await;
            (first, second)
        };
        let ((first, second), ()) = tokio::join!(exchange, serve);

        assert_eq!(
            first.unwrap().unwrap(),
            Response::ReadHoldingRegisters(vec![0x1111])
        );
        assert_eq!(
            second.unwrap().unwrap(),
            Response::ReadHoldingRegisters(vec![0x2222])
        );
    }

    #[tokio::test]
    async fn reject_response_with_unexpected_transaction_id() {
        use tokio::io::AsyncWriteExt as _;

        let (transport, mut server) = tokio::io::duplex(256);
        let mut client = Client::new(transport, Slave(1));

        let serve = async {
            read_request(&mut server).await;
            // A transaction id that has not been used by any request so far.
            server
                .write_all(&read_holding_registers_response(5, 0x1111))
                .await
                .unwrap();
        };
        let (response, ()) = tokio::join!(client.call(Request::ReadHoldingRegisters(0, 1)), serve);

        assert!(matches!(
            response,
            Err(crate::Error::Protocol(ProtocolError::HeaderMismatch { .. }))
        ));
    }

    #[tokio::test]
    async fn reject_response_with_transaction_id_that_was_never_sent() {
        use tokio::io::AsyncWriteExt as _;

        let (transport, mut server) = tokio::io::duplex(256);
        let mut client = Client::new(transport, Slave(1));

        let serve = async {
            read_request(&mut server).await;
            // Behind the transaction id of the first request, but there is
            // no earlier request that it could belong to.
            server
                .write_all(&read_holding_registers_response(TransactionId::MAX, 0x1111))
                .await
                .unwrap();
        };
        let (response, ()) = tokio::join!(client.call(Request::ReadHoldingRegisters(0, 1)), serve);

        assert!(matches!(
            response,
            Err(crate::Error::Protocol(ProtocolError::HeaderMismatch { .. }))
        ));
    }

    #[tokio::test]
    async fn recover_from_malformed_frame() {
        use tokio::io::AsyncWriteExt as _;

        let (transport, mut server) = tokio::io::duplex(256);
        let mut client = Client::new(transport, Slave(1));

        let serve = async {
            read_request(&mut server).await;
            // An MBAP header with a length of 0.
            server.write_all(&[0, 0, 0, 0, 0, 0, 1]).await.unwrap();
        };
        let (response, ()) = tokio::join!(client.call(Request::ReadHoldingRegisters(0, 1)), serve);
        assert!(matches!(response, Err(crate::Error::Transport(_))));

        let serve = async {
            let transaction_id = read_request(&mut server).await;
            server
                .write_all(&read_holding_registers_response(transaction_id, 0x2222))
                .await
                .unwrap();
        };
        let (response, ()) = tokio::join!(
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                client.call(Request::ReadHoldingRegisters(7, 1)),
            ),
            serve
        );

        assert_eq!(
            response.unwrap().unwrap().unwrap(),
            Response::ReadHoldingRegisters(vec![0x2222])
        );
    }

    #[tokio::test]
    async fn discard_response_to_request_that_was_abandoned_while_sending() {
        use tokio::io::AsyncWriteExt as _;

        // The transport takes less than one request at a time.
        let (transport, mut server) = tokio::io::duplex(4);
        let mut client = Client::new(transport, Slave(1));

        let abandoned = tokio::time::timeout(
            std::time::Duration::from_millis(10),
            client.call(Request::ReadHoldingRegisters(0, 1)),
        )
        .await;
        assert!(abandoned.is_err());

        let serve = async {
            // The rest of the first request is sent before the second one.
            let first = read_request(&mut server).await;
            let second = read_request(&mut server).await;
            for (transaction_id, word) in [(first, 0x1111), (second, 0x2222)] {
                server
                    .write_all(&read_holding_registers_response(transaction_id, word))
                    .await
                    .unwrap();
            }
        };
        let (response, ()) = tokio::join!(
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                client.call(Request::ReadHoldingRegisters(7, 1)),
            ),
            serve
        );

        assert_eq!(
            response.unwrap().unwrap().unwrap(),
            Response::ReadHoldingRegisters(vec![0x2222])
        );
    }
}
