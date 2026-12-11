/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

mod opcode;
pub use opcode::KeylessOpCode;

mod error;
pub use error::{
    KeylessEncodeError, KeylessLocalError, KeylessRequestDecodeError, KeylessResponseError,
    KeylessResponseErrorCode, KeylessServerError,
};

mod frame;

mod request;
pub use request::{KeylessRequest, KeylessRequestBuilder, KeylessRequestFrame};

mod response;
pub use response::{
    KeylessResponse, KeylessResponseBody, encode_data_response, encode_error_response,
    encode_pong_response,
};

pub const CLOUDFLARE_KEYLESS_DEFAULT_PORT: u16 = 2407;

pub const PROTOCOL_VERSION_MAJOR: u8 = 0x01;
pub const PROTOCOL_VERSION_MINOR: u8 = 0x00;

pub const MESSAGE_HEADER_LENGTH: usize = 8;
pub const MESSAGE_PADDED_LENGTH: usize = 1024;
pub const ITEM_HEADER_LENGTH: usize = 3;
/// Capacity hint for read buffers (padded message plus framing slack).
pub const READ_BUF_CAPACITY: usize = MESSAGE_PADDED_LENGTH + 2;

pub const TAG_DIGEST: u8 = 0x01;
pub const TAG_SNI: u8 = 0x02;
pub const TAG_CLIENT_IP: u8 = 0x03;
pub const TAG_SKI: u8 = 0x04;
pub const TAG_SERVER_IP: u8 = 0x05;
pub const TAG_OPCODE: u8 = 0x11;
pub const TAG_PAYLOAD: u8 = 0x12;
pub const TAG_PADDING: u8 = 0x20;

pub const RSP_OPCODE_DATA: u8 = 0xF0;
pub const RSP_OPCODE_PONG: u8 = 0xF2;
pub const RSP_OPCODE_ERROR: u8 = 0xFF;
