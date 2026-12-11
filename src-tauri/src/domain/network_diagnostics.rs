use serde::{Deserialize, Serialize};

pub const ECHO_COUNT: u32 = 20;
pub const ECHO_TIMEOUT_MS: u32 = 500;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkLink {
    pub adapter: String,
    pub receive_bps: u64,
    pub transmit_bps: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkProbe {
    pub replies: u32,
    pub average_ms: Option<u32>,
    pub receive_errors: Option<u64>,
    pub transmit_errors: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "stage", rename_all = "snake_case", deny_unknown_fields)]
pub enum NetworkReport {
    Link { link: NetworkLink },
    Probe { probe: NetworkProbe },
}
