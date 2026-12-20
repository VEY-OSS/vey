/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use vey_keyless_protocol::KeylessResponseErrorCode;

use super::KeylessResponse;

impl KeylessResponse {
    /// Encode this response into the Cloudflare Keyless wire format.
    pub(crate) fn cloudflare_message(&self) -> Vec<u8> {
        match self {
            KeylessResponse::Data(d) => {
                vey_keyless_protocol::encode_data_response(d.id, &d.payload).unwrap_or_else(|_| {
                    vey_keyless_protocol::encode_error_response(
                        d.id,
                        KeylessResponseErrorCode::InternalError.as_u8(),
                    )
                })
            }
            KeylessResponse::Pong(p) => {
                vey_keyless_protocol::encode_pong_response(p.id, &p.payload).unwrap_or_else(|_| {
                    vey_keyless_protocol::encode_error_response(
                        p.id,
                        KeylessResponseErrorCode::InternalError.as_u8(),
                    )
                })
            }
            KeylessResponse::Error(e) => {
                vey_keyless_protocol::encode_error_response(e.id, e.code.as_u8())
            }
        }
    }
}
