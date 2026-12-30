//! ZAP message-type discriminators (`schema/zap.zap`).

pub const INIT: u64 = 0xa001;
pub const INIT_ACK: u64 = 0xa002;

pub const PUSH: u64 = 0xa010;
pub const RESOLVE: u64 = 0xa012;
pub const REJECT: u64 = 0xa013;

pub const KEYS_SUBSCRIBE: u64 = 0xa050;
pub const KEYS_SNAPSHOT: u64 = 0xa051;
pub const KEYS_ROTATE: u64 = 0xa052;
pub const KEYS_REVOKE: u64 = 0xa053;

pub const PING: u64 = 0xa0f0;
pub const PONG: u64 = 0xa0f1;
pub const ERROR: u64 = 0xa0ff;
