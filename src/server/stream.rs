// SPDX-FileCopyrightText: Copyright (c) 2017-2026 slowtec GmbH <post@slowtec.de>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Modbus server using MBAP or RTU framing over an asynchronous byte stream.
//!
//! MBAP support is available with `stream-server`; RTU support additionally
//! requires `rtu-over-stream-server`.

use std::{fmt::Debug, future::Future, io};

use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::{codec::Framed, sync::CancellationToken};

use crate::{
    codec::tcp as tcp_codec,
    frame::{ExceptionResponse, OptionalResponsePdu, RequestPdu, tcp as tcp_frame},
};

#[cfg(feature = "rtu-over-stream-server")]
use crate::{codec::rtu as rtu_codec, frame::rtu as rtu_frame};

use super::{Service, Terminated};

/// Accept unencrypted stream connections.
pub fn accept_stream_connection<S, C, A, NewService>(
    stream: C,
    peer_addr: A,
    new_service: NewService,
) -> io::Result<Option<(S, C)>>
where
    S: Service + Send + Sync + 'static,
    C: AsyncRead + AsyncWrite,
    NewService: Fn(A) -> io::Result<Option<S>>,
{
    let service = new_service(peer_addr)?;
    Ok(service.map(|service| (service, stream)))
}

#[derive(Debug)]
pub struct Server<Accept> {
    accept: Accept,
}

impl<Accept, Fut, C, A> Server<Accept>
where
    Accept: FnMut() -> Fut,
    Fut: Future<Output = io::Result<(C, A)>>,
    C: AsyncRead + AsyncWrite,
    A: Debug,
{
    /// Create a server with a closure that accepts one connection per call.
    ///
    /// Bind the listener before constructing the server. The closure returns
    /// the accepted stream and its peer address, or an error that stops serving.
    #[must_use]
    pub fn new(accept: Accept) -> Self {
        Self { accept }
    }

    /// Serves incoming connections using MBAP framing.
    ///
    /// `OnConnected` is responsible for creating both the service and the
    /// transport layer for the accepted stream. If `OnConnected` returns
    /// with `Err` then listening stops and [`Self::serve()`] returns with an error.
    /// If `OnConnected` returns `Ok(None)` then the connection is rejected
    /// but [`Self::serve()`] continues listening for new connections.
    pub async fn serve<S, T, F, OnConnected, OnProcessError>(
        &mut self,
        on_connected: &OnConnected,
        on_process_error: OnProcessError,
    ) -> io::Result<()>
    where
        S: Service + Send + Sync + 'static,
        S::Request: From<tcp_frame::RequestAdu<'static>> + Send,
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        OnConnected: Fn(C, A) -> F,
        F: Future<Output = io::Result<Option<(S, T)>>>,
        OnProcessError: FnOnce(io::Error) + Clone + Send + 'static,
    {
        self.serve_with(on_connected, on_process_error, |transport, service| {
            process_mbap(
                Framed::new(transport, tcp_codec::ServerCodec::default()),
                service,
            )
        })
        .await
    }

    /// Serves incoming connections using RTU frames with CRC, without an MBAP header.
    ///
    /// The `on_connected` callback behaves as in [`Self::serve`].
    #[cfg(feature = "rtu-over-stream-server")]
    pub async fn serve_rtu<S, T, F, OnConnected, OnProcessError>(
        &mut self,
        on_connected: &OnConnected,
        on_process_error: OnProcessError,
    ) -> io::Result<()>
    where
        S: Service + Send + Sync + 'static,
        S::Request: From<rtu_frame::RequestAdu<'static>> + Send,
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        OnConnected: Fn(C, A) -> F,
        F: Future<Output = io::Result<Option<(S, T)>>>,
        OnProcessError: FnOnce(io::Error) + Clone + Send + 'static,
    {
        self.serve_with(on_connected, on_process_error, |transport, service| {
            process_rtu(
                Framed::new(transport, rtu_codec::ServerCodec::default()),
                service,
            )
        })
        .await
    }

    /// Starts an abortable Modbus server using MBAP framing.
    ///
    /// Warning: Request processing is not scoped and could be aborted at any internal await point!
    /// See also: <https://rust-lang.github.io/wg-async/vision/roadmap/scopes.html#cancellation>
    pub async fn serve_until<S, T, F, X, OnConnected, OnProcessError>(
        mut self,
        on_connected: &OnConnected,
        on_process_error: OnProcessError,
        abort_signal: X,
    ) -> io::Result<Terminated>
    where
        S: Service + Send + Sync + 'static,
        S::Request: From<tcp_frame::RequestAdu<'static>> + Send,
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        X: Future<Output = ()> + Sync + Send + 'static,
        OnConnected: Fn(C, A) -> F,
        F: Future<Output = io::Result<Option<(S, T)>>>,
        OnProcessError: FnOnce(io::Error) + Clone + Send + 'static,
    {
        run_until(self.serve(on_connected, on_process_error), abort_signal).await
    }

    /// Starts an abortable Modbus server using RTU framing.
    ///
    /// Request processing can be aborted at any await point, as in [`Self::serve_until`].
    #[cfg(feature = "rtu-over-stream-server")]
    pub async fn serve_rtu_until<S, T, F, X, OnConnected, OnProcessError>(
        mut self,
        on_connected: &OnConnected,
        on_process_error: OnProcessError,
        abort_signal: X,
    ) -> io::Result<Terminated>
    where
        S: Service + Send + Sync + 'static,
        S::Request: From<rtu_frame::RequestAdu<'static>> + Send,
        T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        X: Future<Output = ()> + Sync + Send + 'static,
        OnConnected: Fn(C, A) -> F,
        F: Future<Output = io::Result<Option<(S, T)>>>,
        OnProcessError: FnOnce(io::Error) + Clone + Send + 'static,
    {
        run_until(self.serve_rtu(on_connected, on_process_error), abort_signal).await
    }

    async fn serve_with<S, T, F, OnConnected, OnProcessError, Process, P>(
        &mut self,
        on_connected: &OnConnected,
        on_process_error: OnProcessError,
        process: Process,
    ) -> io::Result<()>
    where
        OnConnected: Fn(C, A) -> F,
        F: Future<Output = io::Result<Option<(S, T)>>>,
        OnProcessError: FnOnce(io::Error) + Clone + Send + 'static,
        Process: Fn(T, S) -> P,
        P: Future<Output = io::Result<()>> + Send + 'static,
    {
        let cancel = CancellationToken::new();
        let _guard = cancel.drop_guard_ref();

        loop {
            let (stream, peer_addr) = (self.accept)().await?;
            log::debug!("Accepted connection from {peer_addr:?}");

            let Some((service, transport)) = on_connected(stream, peer_addr).await? else {
                log::debug!("No service for accepted connection");
                continue;
            };
            let on_process_error = on_process_error.clone();
            let process = process(transport, service);
            let cancel = cancel.clone();

            tokio::spawn(async move {
                if let Some(Err(err)) = cancel.run_until_cancelled(process).await {
                    on_process_error(err);
                }
            });
        }
    }
}

async fn run_until(
    serve: impl Future<Output = io::Result<()>>,
    abort_signal: impl Future<Output = ()>,
) -> io::Result<Terminated> {
    tokio::select! {
        res = serve => res.map(|()| Terminated::Finished),
        () = abort_signal.fuse() => Ok(Terminated::Aborted),
    }
}

async fn process_mbap<S, T>(
    mut framed: Framed<T, tcp_codec::ServerCodec>,
    service: S,
) -> io::Result<()>
where
    S: Service + Send + Sync + 'static,
    S::Request: From<tcp_frame::RequestAdu<'static>> + Send,
    T: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let Some(request_adu) = framed.next().await.transpose().inspect_err(|err| {
            log::debug!("Failed to receive and decode request ADU: {err}");
        })?
        else {
            log::debug!("Connection has been closed");
            break;
        };

        let tcp_frame::RequestAdu {
            hdr,
            pdu: RequestPdu(request),
        } = &request_adu;
        let hdr = *hdr;
        let fc = request.function_code();
        let OptionalResponsePdu(Some(response_pdu)) = service
            .call(request_adu.into())
            .await
            .map(Into::into)
            .map_err(|e| ExceptionResponse {
                function: fc,
                exception: e.into(),
            })
            .into()
        else {
            log::trace!("No response for request {hdr:?} (function = {fc})");
            continue;
        };

        framed
            .send(tcp_frame::ResponseAdu {
                hdr,
                pdu: response_pdu,
            })
            .await
            .inspect_err(|err| {
                log::debug!("Failed to send response for request {hdr:?} (function = {fc}): {err}");
            })?;
    }

    Ok(())
}

#[cfg(feature = "rtu-over-stream-server")]
async fn process_rtu<S, T>(
    mut framed: Framed<T, rtu_codec::ServerCodec>,
    service: S,
) -> io::Result<()>
where
    S: Service + Send + Sync + 'static,
    S::Request: From<rtu_frame::RequestAdu<'static>> + Send,
    T: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let Some(request_adu) = framed.next().await.transpose().inspect_err(|err| {
            log::debug!("Failed to receive and decode request ADU: {err}");
        })?
        else {
            log::debug!("Connection has been closed");
            break;
        };

        let rtu_frame::RequestAdu {
            hdr,
            pdu: RequestPdu(request),
        } = &request_adu;
        let hdr = *hdr;
        let fc = request.function_code();
        let OptionalResponsePdu(Some(response_pdu)) = service
            .call(request_adu.into())
            .await
            .map(Into::into)
            .map_err(|e| ExceptionResponse {
                function: fc,
                exception: e.into(),
            })
            .into()
        else {
            log::trace!("No response for request {hdr:?} (function = {fc})");
            continue;
        };

        framed
            .send(rtu_frame::ResponseAdu {
                hdr,
                pdu: response_pdu,
            })
            .await
            .inspect_err(|err| {
                log::debug!("Failed to send response for request {hdr:?} (function = {fc}): {err}");
            })?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{prelude::*, server::Service};

    use std::{future, sync::Arc, time::Duration};

    enum Framing {
        Mbap,
        #[cfg(feature = "rtu-over-stream-server")]
        Rtu,
    }

    #[tokio::test]
    async fn serves_an_in_memory_stream_from_a_stateful_accept_closure() {
        assert_serves_in_memory(Framing::Mbap).await;
    }

    #[cfg(feature = "rtu-over-stream-server")]
    #[tokio::test]
    async fn serves_rtu_over_an_in_memory_stream() {
        assert_serves_in_memory(Framing::Rtu).await;
    }

    async fn assert_serves_in_memory(framing: Framing) {
        #[derive(Clone)]
        struct DummyService {
            response: Response,
        }

        impl Service for DummyService {
            type Request = crate::SlaveRequest<'static>;
            type Response = Response;
            type Exception = ExceptionCode;
            type Future = future::Ready<Result<Self::Response, Self::Exception>>;

            fn call(&self, request: Self::Request) -> Self::Future {
                assert_eq!(request.slave, 7);
                assert_eq!(request.request, Request::ReadInputRegisters(0, 1));
                future::ready(Ok(self.response.clone()))
            }
        }

        let service = Arc::new(DummyService {
            response: Response::ReadInputRegisters(vec![0x33]),
        });
        let on_connected = |stream, peer_addr| {
            future::ready(accept_stream_connection(stream, peer_addr, |peer_addr| {
                assert_eq!(peer_addr, "in-memory peer");
                Ok(Some(Arc::clone(&service)))
            }))
        };

        let (client_io, server_io) = tokio::io::duplex(64);
        let mut pending_connection = Some(server_io);
        let server = Server::new(move || {
            let connection = pending_connection.take();
            async move {
                match connection {
                    Some(stream) => Ok((stream, "in-memory peer")),
                    None => future::pending().await,
                }
            }
        });

        let (stop, stopped) = futures::channel::oneshot::channel();
        let abort_signal = async {
            stopped.await.unwrap();
        };
        let on_process_error = |err| panic!("{err}");
        let serve = async {
            match framing {
                Framing::Mbap => {
                    server
                        .serve_until(&on_connected, on_process_error, abort_signal)
                        .await
                }
                #[cfg(feature = "rtu-over-stream-server")]
                Framing::Rtu => {
                    server
                        .serve_rtu_until(&on_connected, on_process_error, abort_signal)
                        .await
                }
            }
        };
        let client = async {
            let mut client = match framing {
                Framing::Mbap => crate::client::tcp::attach_slave(client_io, Slave(7)),
                #[cfg(feature = "rtu-over-stream-server")]
                Framing::Rtu => crate::client::rtu::attach_slave(client_io, Slave(7)),
            };
            assert_eq!(
                client.read_input_registers(0, 1).await.unwrap().unwrap(),
                [0x33]
            );
            stop.send(()).unwrap();
        };

        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, client)
        })
        .await
        .unwrap();
        assert!(matches!(result.unwrap(), Terminated::Aborted));
    }
}
