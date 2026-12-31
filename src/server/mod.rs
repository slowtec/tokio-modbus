// SPDX-FileCopyrightText: Copyright (c) 2017-2026 slowtec GmbH <post@slowtec.de>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Modbus server skeletons

// TODO: Add missing documentation
#![allow(missing_docs)]

#[cfg(feature = "rtu-server")]
pub mod rtu;

#[cfg(feature = "tcp-server")]
pub mod tcp;

#[cfg(feature = "rtu-over-tcp-server")]
pub mod rtu_over_tcp;

mod service;
pub use self::service::Service;

use crate::{ExceptionCode, Request};

/// Reject read requests whose quantity is outside the range defined by
/// the Modbus specification, before the service builds a response that
/// would exceed the maximum PDU size of 253 bytes.
///
/// The write quantities of `WriteMultipleCoils`, `WriteMultipleRegisters`
/// and `ReadWriteMultipleRegisters` need no check here: they are already
/// bounded by the request PDU size and byte count checks during decoding.
pub(crate) fn validate_read_quantity(request: &Request<'_>) -> Result<(), ExceptionCode> {
    let (quantity, max_quantity) = match request {
        Request::ReadCoils(_, quantity) | Request::ReadDiscreteInputs(_, quantity) => {
            (*quantity, 2000)
        }
        Request::ReadHoldingRegisters(_, quantity)
        | Request::ReadInputRegisters(_, quantity)
        | Request::ReadWriteMultipleRegisters(_, quantity, _, _) => (*quantity, 125),
        _ => return Ok(()),
    };
    if quantity == 0 || quantity > max_quantity {
        return Err(ExceptionCode::IllegalDataValue);
    }
    Ok(())
}

/// Cause for termination
#[derive(Debug, Clone)]
pub enum Terminated {
    /// The server has finished processing.
    Finished,

    /// Processing has been aborted.
    Aborted,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_quantity_limits() {
        for request in [
            Request::ReadCoils(0, 1),
            Request::ReadCoils(0, 2000),
            Request::ReadDiscreteInputs(0, 2000),
            Request::ReadHoldingRegisters(0, 125),
            Request::ReadInputRegisters(0, 125),
            Request::ReadWriteMultipleRegisters(0, 125, 0, [0].as_slice().into()),
        ] {
            assert_eq!(validate_read_quantity(&request), Ok(()), "{request:?}");
        }
        for request in [
            Request::ReadCoils(0, 0),
            Request::ReadCoils(0, 2001),
            Request::ReadDiscreteInputs(0, 2001),
            Request::ReadHoldingRegisters(0, 0),
            Request::ReadHoldingRegisters(0, 126),
            Request::ReadInputRegisters(0, 126),
            Request::ReadWriteMultipleRegisters(0, 126, 0, [0].as_slice().into()),
        ] {
            assert_eq!(
                validate_read_quantity(&request),
                Err(ExceptionCode::IllegalDataValue),
                "{request:?}"
            );
        }
    }
}
