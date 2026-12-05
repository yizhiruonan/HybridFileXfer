//! HybridFileXfer 电脑接收器核心库。
//!
//! 手机端协议、文件落盘、adb 自动连接都放在这里，GUI 和命令行版本共用。

pub mod adb;
pub mod config;
pub mod control;
pub mod discovery;
pub mod engine;
pub mod i18n;
pub mod journal;
pub mod log;
pub mod netif;
pub mod pairing;
pub mod progress;
pub mod proto;
/// 二维码：把「连上这台电脑」的信息编成位图（GUI 显示 + 单测都在这里）
pub mod qr;
pub mod queue;
pub mod ratelimit;
pub mod receiver;
pub mod session;
pub mod sendto;
pub mod pending;
pub mod util;
pub mod webserve;