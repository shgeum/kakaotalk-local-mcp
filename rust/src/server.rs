use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use rmcp::ErrorData;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer, ServiceExt};
use serde_json::{Map, Value};

use crate::VERSION;
use crate::config::load_settings;
use crate::errors::{Error, Result};
use crate::service::KakaoService;

const INSTRUCTIONS: &str = "Fail-closed, read-only KakaoTalk PC bridge. Use only room_id \
    values from kakao_allowed_rooms. It cannot send messages.";

/// Names, descriptions and schemas of the Python edition's tools, without its
/// three send tools.
static TOOLS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
    let listed: ListToolsResult =
        serde_json::from_str(include_str!("tools.json")).expect("bundled tool list is valid");
    listed.tools
});

/// Tool arguments, with the lenient scalar coercion MCP clients rely on.
struct Arguments(Map<String, Value>);

type ArgumentResult<T> = std::result::Result<T, String>;

impl Arguments {
    fn optional_string(&self, key: &str) -> ArgumentResult<Option<String>> {
        match self.0.get(key) {
            None => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(format!("{key}\n  Input should be a valid string")),
        }
    }

    fn string(&self, key: &str) -> ArgumentResult<String> {
        self.optional_string(key)?
            .ok_or_else(|| format!("{key}\n  Field required"))
    }

    fn string_or_empty(&self, key: &str) -> ArgumentResult<String> {
        Ok(self.optional_string(key)?.unwrap_or_default())
    }

    fn nullable_string(&self, key: &str) -> ArgumentResult<Option<String>> {
        match self.0.get(key) {
            Some(Value::Null) => Ok(None),
            // Some clients can only send strings, so "null" also means no filter.
            Some(Value::String(value)) if value == "null" => Ok(None),
            _ => self.optional_string(key),
        }
    }

    fn integer(&self, key: &str, default: i64) -> ArgumentResult<i64> {
        let value = match self.0.get(key) {
            None => Some(default),
            Some(Value::String(value)) => value.trim().parse().ok(),
            Some(Value::Bool(value)) => Some(i64::from(*value)),
            // Out-of-range values saturate; every caller clamps the result.
            Some(value) => value.as_i64().or_else(|| {
                value
                    .as_f64()
                    .filter(|number| number.fract() == 0.0)
                    .map(|number| number as i64)
            }),
        };
        value.ok_or_else(|| format!("{key}\n  Input should be a valid integer"))
    }
}

type ToolCall = Box<dyn FnOnce(&mut KakaoService) -> Result<Value> + Send>;

/// Validate the arguments of one tool. `None` means the tool does not exist.
fn prepare_call(name: &str, arguments: &Arguments) -> ArgumentResult<Option<ToolCall>> {
    let call: ToolCall = match name {
        "kakao_health" => Box::new(|service| service.health()),
        "kakao_allowed_rooms" => Box::new(|service| service.allowed_rooms()),
        "kakao_read_room" => {
            let room_id = arguments.string("room_id")?;
            let max_messages = arguments.integer("max_messages", 100)?;
            let start_date = arguments.nullable_string("start_date")?;
            let end_date = arguments.nullable_string("end_date")?;
            Box::new(move |service| {
                service.read_room(
                    &room_id,
                    Some(max_messages),
                    start_date.as_deref(),
                    end_date.as_deref(),
                )
            })
        }
        "kakao_read_long_message" => {
            let room_id = arguments.string("room_id")?;
            let log_id = arguments.integer("log_id", -1)?;
            Box::new(move |service| service.read_long_message(&room_id, log_id))
        }
        "kakao_save_attachment" => {
            let room_id = arguments.string("room_id")?;
            let log_id = arguments.integer("log_id", -1)?;
            let index = arguments.integer("index", 0)?;
            Box::new(move |service| service.save_attachment(&room_id, log_id, index))
        }
        "kakao_observe_room" => {
            let room_id = arguments.string("room_id")?;
            Box::new(move |service| service.observe_room(&room_id))
        }
        "kakao_poll_events" => {
            let room_id = arguments.nullable_string("room_id")?;
            let limit = arguments.integer("limit", 20)?;
            Box::new(move |service| service.poll_events(room_id.as_deref(), limit))
        }
        "kakao_poll_schedule_candidates" => {
            let limit = arguments.integer("limit", 20)?;
            Box::new(move |service| service.poll_schedule_candidates(limit))
        }
        "kakao_get_schedule_candidate" => {
            let candidate_id = arguments.string("candidate_id")?;
            Box::new(move |service| service.get_schedule_candidate(&candidate_id))
        }
        "kakao_update_schedule_candidate" => {
            let candidate_id = arguments.string("candidate_id")?;
            let status = arguments.string("status")?;
            let calendar_event_id = arguments.string_or_empty("calendar_event_id")?;
            Box::new(move |service| {
                service.update_schedule_candidate(&candidate_id, &status, &calendar_event_id)
            })
        }
        _ => return Ok(None),
    };
    Ok(Some(call))
}

fn tool_error(message: String) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message)])
}

/// Business failures are ordinary results with `ok: false`, not MCP errors.
fn tool_result(value: Value) -> CallToolResult {
    let text = serde_json::to_string_pretty(&value).unwrap_or_default();
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = Some(value);
    result
}

#[derive(Clone)]
struct KakaoServer {
    config: Option<PathBuf>,
    /// Loaded on the first call, so that a configuration fixed later is picked
    /// up. The lock also serializes access to the KakaoTalk UI.
    service: Arc<Mutex<Option<KakaoService>>>,
}

impl KakaoServer {
    fn run(&self, name: &str, call: ToolCall) -> CallToolResult {
        // Calls keep no half-finished state in the service, so it stays usable
        // after a panic.
        let mut slot = self.service.lock().unwrap_or_else(PoisonError::into_inner);
        let service = match &mut *slot {
            Some(service) => service,
            empty => match load_settings(self.config.as_deref())
                .and_then(KakaoService::from_settings)
            {
                Ok(service) => empty.insert(service),
                Err(error) => return tool_error(format!("Error executing tool {name}: {error}")),
            },
        };
        tool_result(call(service).unwrap_or_else(|error| error.to_json()))
    }
}

impl ServerHandler for KakaoServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("hermes-kakao-mcp", VERSION))
            .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(TOOLS.clone()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, ErrorData> {
        let name = request.name.into_owned();
        let arguments = Arguments(request.arguments.unwrap_or_default());
        let result = match prepare_call(&name, &arguments) {
            Ok(Some(call)) => {
                let server = self.clone();
                tokio::task::spawn_blocking(move || server.run(&name, call))
                    .await
                    .unwrap_or_else(|error| tool_result(Error::Internal(Box::new(error)).to_json()))
            }
            Ok(None) => tool_error(format!("Unknown tool: {name}")),
            Err(problem) => tool_error(format!(
                "Error executing tool {name}: 1 validation error for {name}Arguments\n{problem}"
            )),
        };
        Ok(result.into())
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        TOOLS.iter().find(|tool| tool.name == name).cloned()
    }
}

/// Serve MCP over stdio until the client disconnects.
pub fn serve(config: Option<PathBuf>) -> std::result::Result<(), Box<dyn std::error::Error>> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let server = KakaoServer {
                config,
                service: Arc::default(),
            };
            server
                .serve(rmcp::transport::stdio())
                .await?
                .waiting()
                .await?;
            Ok(())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_listed_tool_is_implemented() {
        assert_eq!(TOOLS.len(), 10);
        for tool in TOOLS.iter() {
            let required = tool.input_schema.get("required").and_then(Value::as_array);
            let arguments = required
                .into_iter()
                .flatten()
                .map(|key| {
                    let key = key.as_str().unwrap().to_owned();
                    let value = if key == "log_id" {
                        json!(7)
                    } else {
                        json!("x")
                    };
                    (key, value)
                })
                .collect();
            let call = prepare_call(&tool.name, &Arguments(arguments));
            assert!(matches!(call, Ok(Some(_))), "{}", tool.name);
        }
    }

    #[test]
    fn arguments_are_validated() {
        let arguments = Arguments(
            json!({"a": "3", "b": 4.0, "c": "x", "d": 1.5, "e": null, "f": true})
                .as_object()
                .unwrap()
                .clone(),
        );
        assert_eq!(arguments.integer("a", 0), Ok(3));
        assert_eq!(arguments.integer("b", 0), Ok(4));
        assert_eq!(arguments.integer("missing", 7), Ok(7));
        for key in ["c", "d", "e"] {
            assert!(arguments.integer(key, 0).is_err());
        }
        assert_eq!(arguments.nullable_string("e"), Ok(None));
        for key in ["b", "e", "missing"] {
            assert!(arguments.string(key).is_err());
        }
    }
}
