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

use privchat_protocol::protocol::ChannelType as WireChannelType;
use serde::{Deserialize, Serialize};
use sqlx::Type;

/// 频道类型（数据库兼容）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, Default)]
#[sqlx(type_name = "smallint")]
pub enum ChannelType {
    /// 私聊（1v1）
    #[default]
    Direct = 0,
    /// 群聊（强语义 IM）
    Group = 1,
    /// Room 频道（session-scoped 发布/订阅广播通道）
    Room = 2,
}

impl ChannelType {
    /// 从 i16 转换
    pub fn from_i16(value: i16) -> Self {
        match value {
            0 => ChannelType::Direct,
            1 => ChannelType::Group,
            2 => ChannelType::Room,
            _ => ChannelType::Direct,
        }
    }

    /// 转换为 i16（**DB 表示**：Direct=0, Group=1, Room=2）
    pub fn to_i16(self) -> i16 {
        self as i16
    }

    /// 线上(wire)表示的唯一真源是 `privchat_protocol::protocol::ChannelType`
    /// (Direct=1 / Group=2 / Room=3);本枚举只是 **DB 存储编号**(0/1/2)。
    ///
    /// 两套编号差 1,绝不能混用:把 DB 值当 wire 传下去,Group(DB 1)会被读成
    /// Direct(wire 1)、Room(DB 2)会被读成 Group(wire 2)——subscribe 处理器曾
    /// 因此把群聊订阅当成 Room 去要票据,四天拒绝了 443 次。任何需要 wire 值的地方
    /// 都走这里,不要再手写数字。
    pub fn to_wire(self) -> WireChannelType {
        match self {
            ChannelType::Direct => WireChannelType::Direct,
            ChannelType::Group => WireChannelType::Group,
            ChannelType::Room => WireChannelType::Room,
        }
    }

    pub fn to_wire_u8(self) -> u8 {
        self.to_wire().as_wire()
    }

    pub fn from_wire(value: WireChannelType) -> Self {
        match value {
            WireChannelType::Direct => ChannelType::Direct,
            WireChannelType::Group => ChannelType::Group,
            WireChannelType::Room => ChannelType::Room,
        }
    }

    /// 从 wire 字节解析;0 与未知值是协议错误,返回 None 而不是兜底成 Direct。
    pub fn from_wire_u8(value: u8) -> Option<Self> {
        WireChannelType::from_wire(value).map(Self::from_wire)
    }
}
