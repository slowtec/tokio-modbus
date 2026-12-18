// SPDX-FileCopyrightText: Copyright (c) 2017-2026 slowtec GmbH <post@slowtec.de>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::{io, pin::Pin, task::Poll};

use futures_util::{SinkExt as _, StreamExt as _};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::codec::Framed;

use crate::{
    ProtocolError, Result, codec,
    frame::{rtu::*, *},
    slave::*,
};

use super::{disconnect, verify_response_header};

/// Discards all input that has been received so far without waiting for more.
async fn discard_pending_input<T>(framed: &mut Framed<T, codec::rtu::ClientCodec>) -> io::Result<()>
where
    T: AsyncRead + Unpin,
{
    framed.read_buffer_mut().clear();
    // A transport that is driven by the I/O driver of the runtime only
    // knows of the input that the driver has reported so far. Nothing
    // drives the runtime of the synchronous client between two calls, and
    // an asynchronous task may not have yielded for a while. Yielding lets
    // the driver report the input that has arrived in the meantime. This is
    // only best effort on a multi-threaded runtime: the driver may run on
    // another thread and report input that has just arrived too late.
    tokio::task::yield_now().await;
    let transport = framed.get_mut();
    let mut discarded = [0; 256];
    // Tokio transports return `Poll::Pending` when the budget of the task
    // for cooperative scheduling is used up, even if input is available.
    // That must not be mistaken for "no more input".
    tokio::task::unconstrained(std::future::poll_fn(|cx| {
        loop {
            let mut buf = ReadBuf::new(&mut discarded);
            match Pin::new(&mut *transport).poll_read(cx, &mut buf) {
                // Nothing left to read for now.
                Poll::Pending => return Poll::Ready(Ok(())),
                // End of stream: reported when reading the response.
                Poll::Ready(Ok(())) if buf.filled().is_empty() => return Poll::Ready(Ok(())),
                Poll::Ready(Ok(())) => {
                    log::debug!("Discarding {} pending byte(s)", buf.filled().len());
                }
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
            }
        }
    }))
    .await
}

/// Modbus RTU client
#[derive(Debug)]
pub(crate) struct Client<T> {
    framed: Option<Framed<T, codec::rtu::ClientCodec>>,
    slave_id: SlaveId,
}

impl<T> Client<T>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    pub(crate) fn new(transport: T, slave: Slave) -> Self {
        let framed = Framed::new(transport, codec::rtu::ClientCodec::default());
        let slave_id = slave.into();
        Self {
            slave_id,
            framed: Some(framed),
        }
    }

    fn framed(&mut self) -> io::Result<&mut Framed<T, codec::rtu::ClientCodec>> {
        let Some(framed) = &mut self.framed else {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "disconnected"));
        };
        Ok(framed)
    }

    fn next_request_adu<'a, R>(&self, req: R) -> RequestAdu<'a>
    where
        R: Into<RequestPdu<'a>>,
    {
        let slave_id = self.slave_id;
        let hdr = Header { slave_id };
        let pdu = req.into();
        RequestAdu { hdr, pdu }
    }

    async fn call(&mut self, req: Request<'_>) -> Result<Response> {
        log::debug!("Call {req:?}");

        let req_function_code = req.function_code();
        let req_adu = self.next_request_adu(req);
        let req_hdr = req_adu.hdr;

        let framed = self.framed()?;

        // Bytes that arrived since the previous call can only belong to an
        // earlier exchange, e.g. a response that came in after the caller
        // gave up waiting for it.
        discard_pending_input(framed).await?;
        // What is left of a request that the caller gave up on while it was
        // being sent must not be sent together with this request. The part
        // that was sent is an incomplete frame, which slaves ignore.
        framed.write_buffer_mut().clear();
        framed.send(req_adu).await?;

        let result = loop {
            let res_adu = framed
                .next()
                .await
                .unwrap_or_else(|| Err(io::Error::from(io::ErrorKind::BrokenPipe)))?;
            let ResponseAdu {
                hdr: res_hdr,
                pdu: res_pdu,
            } = res_adu;
            // Only the addressed slave responds to a request. A frame from
            // another slave is a late response to an earlier request.
            //
            // If the addressed slave never responds, this call does not
            // complete, as with a slave that does not respond at all. It
            // is up to the caller to limit the time.
            if let Err(message) = verify_response_header(&req_hdr, &res_hdr) {
                log::warn!("Discarding response from another slave: {message}");
                continue;
            }
            let ResponsePdu(result) = res_pdu;
            break result;
        };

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
        self.slave_id = slave.into();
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

    use core::{
        pin::Pin,
        task::{Context, Poll},
    };
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf, Result};

    use crate::{
        Error,
        service::{rtu::Header, verify_response_header},
    };

    #[test]
    fn validate_same_headers() {
        // Given
        let req_hdr = Header { slave_id: 0 };
        let rsp_hdr = Header { slave_id: 0 };

        // When
        let result = verify_response_header(&req_hdr, &rsp_hdr);

        // Then
        assert!(result.is_ok());
    }

    #[test]
    fn invalid_validate_not_same_slave_id() {
        // Given
        let req_hdr = Header { slave_id: 0 };
        let rsp_hdr = Header { slave_id: 5 };

        // When
        let result = verify_response_header(&req_hdr, &rsp_hdr);

        // Then
        assert!(result.is_err());
    }

    #[derive(Debug)]
    struct MockTransport;

    impl Unpin for MockTransport {}

    impl AsyncRead for MockTransport {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for MockTransport {
        fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<Result<usize>> {
            Poll::Ready(Ok(2))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<()>> {
            unimplemented!()
        }
    }

    #[tokio::test]
    async fn handle_broken_pipe() {
        let transport = MockTransport;
        let mut client =
            crate::service::rtu::Client::new(transport, crate::service::rtu::Slave::broadcast());
        let res = client
            .call(crate::service::rtu::Request::ReadCoils(0x00, 5))
            .await;
        assert!(res.is_err());
        let err = res.err().unwrap();
        assert!(
            matches!(err, Error::Transport(err) if err.kind() == std::io::ErrorKind::BrokenPipe)
        );
    }

    /// Appends the CRC to the bytes of an RTU frame.
    fn with_crc(mut frame: Vec<u8>) -> Vec<u8> {
        let mut crc: u16 = 0xFFFF;
        for byte in &frame {
            crc ^= u16::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 0 {
                    crc >> 1
                } else {
                    (crc >> 1) ^ 0xA001
                };
            }
        }
        frame.extend_from_slice(&crc.to_le_bytes());
        frame
    }

    /// An RTU frame with a "read holding registers" response for one register.
    fn read_holding_registers_response(slave_id: u8, word: u16) -> Vec<u8> {
        let mut frame = vec![slave_id, 0x03, 0x02];
        frame.extend_from_slice(&word.to_be_bytes());
        with_crc(frame)
    }

    async fn read_request<S: AsyncRead + Unpin>(server: &mut S) {
        use tokio::io::AsyncReadExt as _;
        // Slave id + function code + address + quantity + CRC
        let mut request = [0; 8];
        server.read_exact(&mut request).await.unwrap();
    }

    #[tokio::test]
    async fn discard_input_received_before_the_request() {
        use tokio::io::AsyncWriteExt as _;

        let (transport, mut server) = tokio::io::duplex(256);
        let mut client = crate::service::rtu::Client::new(transport, crate::Slave(1));

        // The late response to an earlier request is already waiting.
        server
            .write_all(&read_holding_registers_response(1, 0x1111))
            .await
            .unwrap();

        let serve = async {
            read_request(&mut server).await;
            server
                .write_all(&read_holding_registers_response(1, 0x2222))
                .await
                .unwrap();
        };
        let (response, ()) = tokio::join!(
            client.call(crate::Request::ReadHoldingRegisters(7, 1)),
            serve
        );

        assert_eq!(
            response.unwrap().unwrap(),
            crate::Response::ReadHoldingRegisters(vec![0x2222])
        );
    }

    #[tokio::test]
    async fn discard_more_input_than_fits_into_one_read() {
        use tokio::io::AsyncWriteExt as _;

        let (transport, mut server) = tokio::io::duplex(4096);
        let mut client = crate::service::rtu::Client::new(transport, crate::Slave(1));

        for _ in 0..200 {
            server
                .write_all(&read_holding_registers_response(1, 0x1111))
                .await
                .unwrap();
        }

        let serve = async {
            read_request(&mut server).await;
            server
                .write_all(&read_holding_registers_response(1, 0x2222))
                .await
                .unwrap();
        };
        let (response, ()) = tokio::join!(
            client.call(crate::Request::ReadHoldingRegisters(7, 1)),
            serve
        );

        assert_eq!(
            response.unwrap().unwrap(),
            crate::Response::ReadHoldingRegisters(vec![0x2222])
        );
    }

    #[tokio::test]
    async fn discard_input_when_the_task_budget_is_used_up() {
        use core::future::Future as _;
        use tokio::io::AsyncWriteExt as _;

        let (transport, mut server) = tokio::io::duplex(256);
        let mut client = crate::service::rtu::Client::new(transport, crate::Slave(1));

        // The late response to an earlier request is already waiting.
        server
            .write_all(&read_holding_registers_response(1, 0x1111))
            .await
            .unwrap();
        let server = tokio::spawn(async move {
            read_request(&mut server).await;
            server
                .write_all(&read_holding_registers_response(1, 0x2222))
                .await
                .unwrap();
            server
        });

        let (mut busy, mut feed) = tokio::io::duplex(1 << 16);
        feed.write_all(&[0; 4096]).await.unwrap();

        let mut budget_is_used_up = false;
        let mut call = std::pin::pin!(client.call(crate::Request::ReadHoldingRegisters(7, 1)));
        let response = std::future::poll_fn(|cx| {
            if !budget_is_used_up {
                // Read until Tokio forces the task to yield.
                loop {
                    let mut byte = [0; 1];
                    let mut buf = tokio::io::ReadBuf::new(&mut byte);
                    if Pin::new(&mut busy).poll_read(cx, &mut buf).is_pending() {
                        break;
                    }
                }
                budget_is_used_up = true;
            }
            call.as_mut().poll(cx)
        })
        .await;

        assert_eq!(
            response.unwrap().unwrap(),
            crate::Response::ReadHoldingRegisters(vec![0x2222])
        );
        drop(server);
    }

    #[tokio::test]
    async fn discard_rest_of_request_that_was_abandoned_while_sending() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        // The transport takes half a request at a time.
        let (transport, mut server) = tokio::io::duplex(4);
        let mut client = crate::service::rtu::Client::new(transport, crate::Slave(1));

        let abandoned = tokio::time::timeout(
            std::time::Duration::from_millis(10),
            client.call(crate::Request::ReadHoldingRegisters(0, 1)),
        )
        .await;
        assert!(abandoned.is_err());

        let serve = async {
            // The first half of the abandoned request ...
            let mut incomplete = [0; 4];
            server.read_exact(&mut incomplete).await.unwrap();
            assert_eq!(incomplete, [0x01, 0x03, 0x00, 0x00]);
            // ... is followed by the next request, not by its second half.
            let mut request = [0; 8];
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(
                request.to_vec(),
                with_crc(vec![0x01, 0x03, 0x00, 0x07, 0x00, 0x01])
            );
            server
                .write_all(&read_holding_registers_response(1, 0x2222))
                .await
                .unwrap();
        };
        let (response, ()) = tokio::join!(
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                client.call(crate::Request::ReadHoldingRegisters(7, 1)),
            ),
            serve
        );

        assert_eq!(
            response.unwrap().unwrap().unwrap(),
            crate::Response::ReadHoldingRegisters(vec![0x2222])
        );
    }

    /// Input on a transport of the operating system is only noticed when the
    /// I/O driver of the runtime has run since it arrived.
    #[cfg(all(unix, feature = "tcp"))]
    #[tokio::test]
    async fn discard_input_that_the_runtime_has_not_noticed_yet() {
        use std::io::{Read as _, Write as _};

        let (transport, mut server) = std::os::unix::net::UnixStream::pair().unwrap();
        transport.set_nonblocking(true).unwrap();
        let transport = tokio::net::UnixStream::from_std(transport).unwrap();
        let mut client = crate::service::rtu::Client::new(transport, crate::Slave(1));

        // The late response to an earlier request arrives, and the next
        // request is made without yielding to the runtime in between.
        server
            .write_all(&read_holding_registers_response(1, 0x1111))
            .unwrap();
        let server = std::thread::spawn(move || {
            let mut request = [0; 8];
            server.read_exact(&mut request).unwrap();
            server
                .write_all(&read_holding_registers_response(1, 0x2222))
                .unwrap();
            server
        });

        let response = client
            .call(crate::Request::ReadHoldingRegisters(7, 1))
            .await;
        drop(server.join().unwrap());

        assert_eq!(
            response.unwrap().unwrap(),
            crate::Response::ReadHoldingRegisters(vec![0x2222])
        );
    }

    #[tokio::test]
    async fn discard_response_from_another_slave() {
        use tokio::io::AsyncWriteExt as _;

        let (transport, mut server) = tokio::io::duplex(256);
        let mut client = crate::service::rtu::Client::new(transport, crate::Slave(1));

        let serve = async {
            read_request(&mut server).await;
            // Slave 2 responds late to an earlier request, then slave 1 responds.
            server
                .write_all(&read_holding_registers_response(2, 0x1111))
                .await
                .unwrap();
            server
                .write_all(&read_holding_registers_response(1, 0x2222))
                .await
                .unwrap();
        };
        let (response, ()) = tokio::join!(
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                client.call(crate::Request::ReadHoldingRegisters(7, 1)),
            ),
            serve
        );

        assert_eq!(
            response.unwrap().unwrap().unwrap(),
            crate::Response::ReadHoldingRegisters(vec![0x2222])
        );
    }
}
