use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// One boot attempt of a client.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootLogEntry {
    pub id: String,
    pub client_id: String,
    pub image_id: Option<String>,
    /// Current name of the image, absent once it is deleted.
    pub image_name: Option<String>,
    pub boot_time: DateTime<Utc>,
    /// `None`: a disk session was seen, but the system never confirmed it runs.
    pub success: Option<bool>,
    /// From the boot script to the first check-in of Diskless Client.
    pub duration_ms: Option<i64>,
    pub message: Option<String>,
}
