//! 小智音箱 - 纯逻辑核心层
//!
//! 本 crate 只包含**与硬件无关**的纯逻辑，可在 host (std) 上单元测试：
//! - 音量/增益映射
//! - 采样率与 I2S 时钟计算
//! - Codec 寄存器配置序列
//! - 音频状态机
//! - 板级规则 (电源状态分类等)
//!
//! 硬件相关代码（I2S/I2C 寄存器读写、DMA）放在 `xiaozhi-s3` 固件 crate。

#![no_std]
#![deny(unsafe_code)]

pub mod aes;
pub mod audio;
pub mod board;
pub mod config_store;
pub mod dhcp;
pub mod dialog;
pub mod display;
pub mod hil;
pub mod http;
pub mod idle;
pub mod image_check;
pub mod json_scan;
pub mod mcp;
pub mod mqtt;
pub mod ota;
pub mod port;
pub mod protocol;
pub mod server_msg;
pub mod sha1;
pub mod sha256;
pub mod udp;
pub mod ws;
