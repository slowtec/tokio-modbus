// SPDX-FileCopyrightText: Copyright (c) 2017-2026 slowtec GmbH <post@slowtec.de>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Synchronous Modbus client

#[cfg(feature = "rtu-sync")]
pub mod rtu;

#[cfg(feature = "tcp-sync")]
pub mod tcp;

use std::{future::Future, io, time::Duration};

use futures_util::future::Either;

use crate::{Result, Slave, frame::*};

use super::{
    Client as AsyncClient, Context as AsyncContext, Reader as _, SlaveContext, Writer as _,
};

fn block_on_with_timeout<T, E>(
    runtime: &tokio::runtime::Runtime,
    timeout: Option<Duration>,
    task: impl Future<Output = std::result::Result<T, E>>,
) -> std::result::Result<T, E>
where
    E: From<io::Error>,
{
    let task = if let Some(duration) = timeout {
        Either::Left(async move {
            tokio::time::timeout(duration, task)
                .await
                .unwrap_or_else(|elapsed| {
                    Err(io::Error::new(io::ErrorKind::TimedOut, elapsed).into())
                })
        })
    } else {
        Either::Right(task)
    };
    runtime.block_on(task)
}

/// A transport independent synchronous client trait.
pub trait Client: SlaveContext {
    fn call(&mut self, req: Request<'_>) -> Result<Response>;
}

/// A transport independent synchronous reader trait.
///
/// The synchronous counterpart of the asynchronous [`Reader`](`crate::client::Reader`) trait.
pub trait Reader: Client {
    fn read_coils(&mut self, addr: Address, cnt: Quantity) -> Result<Vec<Coil>>;
    fn read_discrete_inputs(&mut self, addr: Address, cnt: Quantity) -> Result<Vec<Coil>>;
    fn read_input_registers(&mut self, addr: Address, cnt: Quantity) -> Result<Vec<Word>>;
    fn read_holding_registers(&mut self, addr: Address, cnt: Quantity) -> Result<Vec<Word>>;
    fn read_write_multiple_registers(
        &mut self,
        read_addr: Address,
        read_count: Quantity,
        write_addr: Address,
        write_data: &[Word],
    ) -> Result<Vec<Word>>;
    fn read_file_record(
        &mut self,
        sub_requests: &[ReadFileRecordSubRequest],
    ) -> Result<Vec<ReadFileRecordSubResponse>>;
    fn read_fifo_queue(&mut self, addr: Address) -> Result<Vec<Word>>;
    fn read_device_identification(
        &mut self,
        read_code: ReadCode,
        object_id: ObjectId,
    ) -> Result<ReadDeviceIdentificationResponse>;
}

/// A transport independent synchronous writer trait.
///
/// The synchronous counterpart of the asynchronous [`Writer`](`crate::client::Writer`) trait.
pub trait Writer: Client {
    fn write_single_coil(&mut self, addr: Address, coil: Coil) -> Result<()>;
    fn write_multiple_coils(&mut self, addr: Address, coils: &[Coil]) -> Result<()>;
    fn write_single_register(&mut self, addr: Address, word: Word) -> Result<()>;
    fn write_multiple_registers(&mut self, addr: Address, words: &[Word]) -> Result<()>;
    fn masked_write_register(&mut self, addr: Address, and_mask: Word, or_mask: Word)
    -> Result<()>;
    fn write_file_record(
        &mut self,
        sub_requests: &[WriteFileRecordSubRequest],
    ) -> Result<Vec<WriteFileRecordSubRequest>>;
}

/// A synchronous Modbus client context.
#[allow(missing_debug_implementations)]
pub struct Context {
    runtime: tokio::runtime::Runtime,
    async_ctx: AsyncContext,
    timeout: Option<Duration>,
}

impl Context {
    /// Returns the current timeout.
    pub const fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// Sets a timeout duration for all subsequent operations.
    ///
    /// The timeout is disabled by passing `None`.
    pub fn set_timeout(&mut self, duration: impl Into<Option<Duration>>) {
        self.timeout = duration.into();
    }

    /// Disables the timeout for all subsequent operations.
    pub fn reset_timeout(&mut self) {
        self.timeout = None;
    }
}

impl Client for Context {
    fn call(&mut self, req: Request<'_>) -> Result<Response> {
        block_on_with_timeout(&self.runtime, self.timeout, self.async_ctx.call(req))
    }
}

impl SlaveContext for Context {
    fn set_slave(&mut self, slave: Slave) {
        self.async_ctx.set_slave(slave);
    }
}

impl Reader for Context {
    fn read_coils(&mut self, addr: Address, cnt: Quantity) -> Result<Vec<Coil>> {
        block_on_with_timeout(
            &self.runtime,
            self.timeout,
            self.async_ctx.read_coils(addr, cnt),
        )
    }

    fn read_discrete_inputs(&mut self, addr: Address, cnt: Quantity) -> Result<Vec<Coil>> {
        block_on_with_timeout(
            &self.runtime,
            self.timeout,
            self.async_ctx.read_discrete_inputs(addr, cnt),
        )
    }

    fn read_input_registers(&mut self, addr: Address, cnt: Quantity) -> Result<Vec<Word>> {
        block_on_with_timeout(
            &self.runtime,
            self.timeout,
            self.async_ctx.read_input_registers(addr, cnt),
        )
    }

    fn read_holding_registers(&mut self, addr: Address, cnt: Quantity) -> Result<Vec<Word>> {
        block_on_with_timeout(
            &self.runtime,
            self.timeout,
            self.async_ctx.read_holding_registers(addr, cnt),
        )
    }

    fn read_write_multiple_registers(
        &mut self,
        read_addr: Address,
        read_count: Quantity,
        write_addr: Address,
        write_data: &[Word],
    ) -> Result<Vec<Word>> {
        block_on_with_timeout(
            &self.runtime,
            self.timeout,
            self.async_ctx
                .read_write_multiple_registers(read_addr, read_count, write_addr, write_data),
        )
    }

    fn read_file_record(
        &mut self,
        sub_requests: &[ReadFileRecordSubRequest],
    ) -> Result<Vec<ReadFileRecordSubResponse>> {
        block_on_with_timeout(
            &self.runtime,
            self.timeout,
            self.async_ctx.read_file_record(sub_requests),
        )
    }

    fn read_fifo_queue(&mut self, addr: Address) -> Result<Vec<Word>> {
        block_on_with_timeout(
            &self.runtime,
            self.timeout,
            self.async_ctx.read_fifo_queue(addr),
        )
    }

    fn read_device_identification(
        &mut self,
        read_code: ReadCode,
        object_id: ObjectId,
    ) -> Result<ReadDeviceIdentificationResponse> {
        block_on_with_timeout(
            &self.runtime,
            self.timeout,
            self.async_ctx
                .read_device_identification(read_code, object_id),
        )
    }
}

impl Writer for Context {
    fn write_single_register(&mut self, addr: Address, data: Word) -> Result<()> {
        block_on_with_timeout(
            &self.runtime,
            self.timeout,
            self.async_ctx.write_single_register(addr, data),
        )
    }

    fn write_multiple_registers(&mut self, addr: Address, data: &[Word]) -> Result<()> {
        block_on_with_timeout(
            &self.runtime,
            self.timeout,
            self.async_ctx.write_multiple_registers(addr, data),
        )
    }

    fn write_single_coil(&mut self, addr: Address, data: Coil) -> Result<()> {
        block_on_with_timeout(
            &self.runtime,
            self.timeout,
            self.async_ctx.write_single_coil(addr, data),
        )
    }

    fn write_multiple_coils(&mut self, addr: Address, data: &[Coil]) -> Result<()> {
        block_on_with_timeout(
            &self.runtime,
            self.timeout,
            self.async_ctx.write_multiple_coils(addr, data),
        )
    }

    fn masked_write_register(
        &mut self,
        addr: Address,
        and_mask: Word,
        or_mask: Word,
    ) -> Result<()> {
        block_on_with_timeout(
            &self.runtime,
            self.timeout,
            self.async_ctx
                .masked_write_register(addr, and_mask, or_mask),
        )
    }

    fn write_file_record(
        &mut self,
        sub_requests: &[WriteFileRecordSubRequest],
    ) -> Result<Vec<WriteFileRecordSubRequest>> {
        block_on_with_timeout(
            &self.runtime,
            self.timeout,
            self.async_ctx.write_file_record(sub_requests),
        )
    }
}

#[cfg(all(test, unix, feature = "rtu", feature = "tcp"))]
mod tests {
    use std::{
        io::{Read as _, Write as _},
        os::unix::net::UnixStream,
        time::Duration,
    };

    use super::*;

    /// An RTU frame with a "read holding registers" response for one register.
    fn read_holding_registers_response(slave_id: u8, word: u16) -> Vec<u8> {
        let mut frame = vec![slave_id, 0x03, 0x02];
        frame.extend_from_slice(&word.to_be_bytes());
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

    fn read_request(server: &mut UnixStream) {
        // Slave id + function code + address + quantity + CRC
        let mut request = [0; 8];
        server.read_exact(&mut request).unwrap();
    }

    /// Between two calls nothing drives the runtime of the synchronous
    /// client, so it does not notice by itself that input has arrived.
    #[test]
    fn rtu_discards_response_that_arrived_between_two_calls() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        let (transport, mut server) = UnixStream::pair().unwrap();
        transport.set_nonblocking(true).unwrap();
        let transport = {
            let _guard = runtime.enter();
            tokio::net::UnixStream::from_std(transport).unwrap()
        };
        let mut context = Context {
            runtime,
            async_ctx: crate::client::rtu::attach_slave(transport, Slave(1)),
            timeout: Some(Duration::from_millis(50)),
        };

        // The slave does not respond to the first request in time ...
        let timed_out = context.read_holding_registers(0, 1);
        assert!(
            matches!(timed_out, Err(crate::Error::Transport(err)) if err.kind() == io::ErrorKind::TimedOut)
        );
        read_request(&mut server);
        // ... but before the next request is sent.
        server
            .write_all(&read_holding_registers_response(1, 0x1111))
            .unwrap();

        let server = std::thread::spawn(move || {
            read_request(&mut server);
            server
                .write_all(&read_holding_registers_response(1, 0x2222))
                .unwrap();
            server
        });
        context.set_timeout(Duration::from_secs(5));
        let words = context.read_holding_registers(7, 1).unwrap().unwrap();
        drop(server.join().unwrap());

        assert_eq!(words, [0x2222]);
    }
}
