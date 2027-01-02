use axum::{extract::Query, http::StatusCode, Json};
use serde::Deserialize;
use serde_json::json;

use crate::error::AppError;
use crate::infrastructure::command;

#[derive(Deserialize)]
pub struct LogsQuery {
    unit: Option<String>,
    lines: Option<u32>,
    date: Option<String>,
}

/// Run a synchronous log operation off the request worker.
///
/// Validation failures become 400; I/O, command, and join failures are
/// logged with `context` and reported as a bare 500.
async fn blocking_log_operation<T, F>(context: &'static str, operation: F) -> Result<T, StatusCode>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, AppError> + Send + 'static,
{
    match tokio::task::spawn_blocking(operation).await {
        Ok(result) => log_result(context, result),
        Err(error) => {
            tracing::error!(%error, "{context}");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn log_result<T>(context: &str, result: Result<T, AppError>) -> Result<T, StatusCode> {
    match result {
        Ok(value) => Ok(value),
        Err(AppError::Validation(message)) => {
            tracing::warn!(%message, "{context}");
            Err(StatusCode::BAD_REQUEST)
        }
        Err(error) => {
            tracing::error!(%error, "{context}");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Return one managed service's journal or the application log, optionally
/// restricted to a UTC calendar day. The application log defaults to today.
pub async fn get_logs(
    Query(params): Query<LogsQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let lines = params.lines.unwrap_or(50).clamp(1, 1000);
    let logs = match params.unit {
        Some(unit) => log_result(
            "failed to read service logs",
            command::read_service_logs(&unit, lines, params.date.as_deref()).await,
        )?,
        None => {
            blocking_log_operation("failed to read application logs", move || {
                command::read_logs_for_date(params.date.as_deref(), lines as usize)
            })
            .await?
        }
    };
    Ok(Json(json!({ "text": logs })))
}

pub async fn list_log_dates() -> Result<Json<serde_json::Value>, StatusCode> {
    let dates = blocking_log_operation("failed to list log dates", command::list_log_dates).await?;
    Ok(Json(
        json!({ "dates": dates, "today": chrono::Utc::now().format("%Y-%m-%d").to_string() }),
    ))
}

pub async fn clear_logs() -> Result<Json<serde_json::Value>, StatusCode> {
    blocking_log_operation("failed to clear logs", command::clear_logs).await?;
    tracing::info!("logs cleared by user");
    Ok(Json(json!({ "message": "Logs cleared successfully" })))
}

pub async fn clear_all_logs() -> Result<Json<serde_json::Value>, StatusCode> {
    blocking_log_operation("failed to clear all logs", command::clear_all_logs).await?;
    tracing::info!("all logs cleared by user");
    Ok(Json(json!({ "message": "All logs cleared successfully" })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn log_operations_map_validation_to_bad_request_and_failures_to_server_errors() {
        let invalid = blocking_log_operation::<(), _>("test", || {
            Err(AppError::Validation("bad date".into()))
        })
        .await;
        assert_eq!(invalid, Err(StatusCode::BAD_REQUEST));

        let failed = blocking_log_operation::<(), _>("test", || {
            Err(AppError::Io(std::io::Error::other("disk gone")))
        })
        .await;
        assert_eq!(failed, Err(StatusCode::INTERNAL_SERVER_ERROR));

        let read = blocking_log_operation("test", || Ok("text")).await;
        assert_eq!(read, Ok("text"));
    }

    #[tokio::test]
    async fn unknown_log_units_are_rejected_without_running_journalctl() {
        let response = get_logs(Query(LogsQuery {
            unit: Some("../../etc/shadow".into()),
            lines: None,
            date: None,
        }))
        .await;
        assert_eq!(response.err(), Some(StatusCode::BAD_REQUEST));
    }
}
