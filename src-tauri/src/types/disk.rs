//! Disk management types
//!
//! This module contains all disk and storage-related types and structures.

use serde::Serialize;

/// Dataset operation response
#[derive(Debug, Serialize)]
pub struct DatasetOperationResponse {
    pub success: bool,
    pub message: String,
    pub dataset_name: Option<String>,
}

impl DatasetOperationResponse {
    /// Create a success response
    pub fn success(message: &str, dataset_name: Option<&str>) -> Self {
        Self {
            success: true,
            message: message.to_string(),
            dataset_name: dataset_name.map(|s| s.to_string()),
        }
    }

    /// Create an error response
    pub fn error(message: &str) -> Self {
        Self {
            success: false,
            message: message.to_string(),
            dataset_name: None,
        }
    }
}
