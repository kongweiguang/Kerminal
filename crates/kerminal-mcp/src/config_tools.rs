//! Narrow adapter from MCP to the file-based configuration validator.
//!
//! @author kongweiguang

use kerminal_application::{AppError, preferences::ConfigurationValidationScope};
use rmcp::model::CallToolResult;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    McpServices,
    helpers::{check_cancelled, failure, parse_args, success},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ValidateArgs {
    #[serde(default)]
    scope: Option<String>,
}

/// Validate real configuration through the application-layer read-only validator, and
/// return an invalid report as a normal business result.
pub(crate) async fn validate(
    services: &McpServices,
    arguments: Map<String, Value>,
    cancellation: CancellationToken,
) -> CallToolResult {
    if let Some(cancelled) =
        check_cancelled(&cancellation, "Configuration validation was cancelled")
    {
        return cancelled;
    }
    let args = match parse_args::<ValidateArgs>(arguments) {
        Ok(args) => args,
        Err(error) => return failure(error),
    };
    let scope = match ConfigurationValidationScope::parse(args.scope.as_deref()) {
        Ok(scope) => scope,
        Err(error) => return failure(error),
    };
    let service = match services.require_configuration_validation() {
        Ok(service) => service,
        Err(error) => return failure(error),
    };
    let report = match service.validate(scope).await {
        Ok(report) => report,
        Err(error) => return failure(error),
    };
    let result = match serde_json::to_value(&report) {
        Ok(result) => result,
        Err(error) => {
            return failure(AppError::infrastructure_with_source(
                "Configuration validation report serialization failed",
                error,
            ));
        }
    };
    success(
        format!(
            "配置校验完成：scope={}，checked={}，errors={}，warnings={}。",
            report.scope.as_str(),
            report.checked.len(),
            report.error_count,
            report.warning_count,
        ),
        json!({ "report": result }),
        Vec::new(),
    )
}
