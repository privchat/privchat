// Copyright 2024 Shanghai Boyu Information Technology Co., Ltd.
// https://privchat.dev
//
// Author: zoujiaqing <zoujiaqing@gmail.com>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// RPC 请求消息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RPCMessageRequest {
    /// 路由路径，格式：system/module/action
    pub route: String,
    /// 请求参数 JSON
    pub body: Value,
}

/// RPC 响应消息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RPCMessageResponse {
    /// 状态码
    pub code: i32,
    /// 响应消息
    pub message: String,
    /// 响应数据
    pub data: Option<Value>,
}

impl RPCMessageResponse {
    /// 创建成功响应
    ///
    /// RPC 层不是 HTTP，code == 0 永远表示 success
    pub fn success(data: Value) -> Self {
        Self {
            code: 0,
            message: "OK".to_string(),
            data: Some(data),
        }
    }

    /// 创建成功响应（无数据）
    ///
    /// RPC 层不是 HTTP，code == 0 永远表示 success
    pub fn success_empty() -> Self {
        Self {
            code: 0,
            message: "OK".to_string(),
            data: None,
        }
    }

    /// 创建错误响应
    ///
    /// code != 0 表示错误，常见的错误码：
    /// - 400: ValidationError
    /// - 401: Unauthorized
    /// - 403: Forbidden
    /// - 404: NotFound
    /// - 500: InternalError
    pub fn error(code: i32, message: String) -> Self {
        Self {
            code,
            message,
            data: None,
        }
    }

    /// 检查响应是否成功
    ///
    /// # 返回
    /// - `true`: code == 0，表示成功
    /// - `false`: code != 0，表示错误
    #[inline]
    pub fn is_ok(&self) -> bool {
        self.code == 0
    }

    /// 检查响应是否失败
    ///
    /// # 返回
    /// - `true`: code != 0，表示错误
    /// - `false`: code == 0，表示成功
    #[inline]
    pub fn is_err(&self) -> bool {
        self.code != 0
    }
}

impl RPCMessageRequest {
    pub fn decode(data: &[u8]) -> Result<Self, &'static str> {
        let req: privchat_protocol::RpcRequest =
            privchat_protocol::decode_message(data).map_err(|_| "Invalid RPC request format")?;
        let body = if req.body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&req.body).map_err(|_| "Invalid RPC body JSON")?
        };
        Ok(Self {
            route: req.route,
            body,
        })
    }
}

impl RPCMessageResponse {
    pub fn encode(self) -> anyhow::Result<Vec<u8>> {
        let data = self.data.as_ref().map(serde_json::to_vec).transpose()?;
        Ok(privchat_protocol::encode_message(
            &privchat_protocol::RpcResponse {
                code: self.code,
                message: self.message,
                data,
            },
        )?)
    }
}

#[test]
fn client_wire_preserves_empty_and_invalid_body_semantics() {
    use privchat_protocol::{decode_message, encode_message, RpcRequest, RpcResponse};
    let frame = |body| {
        encode_message(&RpcRequest {
            route: "sync/submit".into(),
            body,
        })
        .unwrap()
    };
    assert_eq!(
        RPCMessageRequest::decode(&[]).unwrap_err(),
        "Invalid RPC request format"
    );
    assert_eq!(
        RPCMessageRequest::decode(&frame(vec![255])).unwrap_err(),
        "Invalid RPC body JSON"
    );
    assert_eq!(
        RPCMessageRequest::decode(&frame(vec![])).unwrap().body,
        Value::Null
    );
    for (response, expected) in [
        (RPCMessageResponse::success_empty(), None),
        (
            RPCMessageResponse::success(Value::Null),
            Some(b"null".to_vec()),
        ),
    ] {
        let decoded: RpcResponse = decode_message(&response.encode().unwrap()).unwrap();
        assert_eq!(decoded.data, expected);
    }
}
