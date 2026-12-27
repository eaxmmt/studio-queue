//! The JSON-RPC lines between a client, this proxy and Studio.

use std::fmt;

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

use crate::json::Fields as _;

/// The id of one of the proxy's own requests to Studio. Its text form can't be a client's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AskId(pub(crate) u64);

const ASK_PREFIX: &str = "__sq_";

impl fmt::Display for AskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{ASK_PREFIX}{}", self.0)
    }
}

impl AskId {
    fn read(id: &Value) -> Option<Self> {
        let number = id.as_str()?.strip_prefix(ASK_PREFIX)?;
        number.parse().ok().map(Self)
    }
}

/// The protocol fields that each request needs since MCP 2026-07-28, to put in the proxy's own.
/// `None` for older clients, which don't send any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProtocolFields(Map<String, Value>);

impl ProtocolFields {
    /// Takes them from a client's request. The rest of its `_meta`, such as a progress token, is
    /// about that request alone.
    fn of(params: &Value) -> Option<Self> {
        const VERSION: &str = "io.modelcontextprotocol/protocolVersion";
        const CLIENT: &str = "io.modelcontextprotocol/clientInfo";
        const CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
        let meta = params.field("_meta");
        let mut fields = Map::new();
        fields.insert(VERSION.to_owned(), meta.get(VERSION)?.clone());
        if let Some(client) = meta.get(CLIENT) {
            fields.insert(CLIENT.to_owned(), client.clone());
        }
        // None, because the proxy could not answer a question from Studio.
        fields.insert(CAPABILITIES.to_owned(), json!({}));
        Some(Self(fields))
    }
}

/// A client's message, as far as the proxy cares.
#[derive(Debug, PartialEq)]
pub(crate) enum FromClient {
    /// Not a request, or one that the proxy has nothing to do with.
    Other,
    ToolsList {
        id: Value,
    },
    Call {
        id: Value,
        tool: String,
        args: Value,
    },
    /// The request with this id is cancelled.
    Cancel {
        id: Value,
    },
}

/// Reads a client's line. If it is a request, `fields` become those of that request: a client may
/// probe with a new protocol and then fall back to an old one, so the last one counts.
pub(crate) fn read_client(line: &[u8], fields: &mut Option<ProtocolFields>) -> FromClient {
    let Ok(Value::Object(mut message)) = serde_json::from_slice(line) else {
        return FromClient::Other;
    };
    let Some(Value::String(method)) = message.remove("method") else {
        return FromClient::Other;
    };
    let mut params = message.remove("params").unwrap_or_default();
    if method == "notifications/cancelled" {
        return match params.get_mut("requestId") {
            Some(id) => FromClient::Cancel { id: id.take() },
            None => FromClient::Other,
        };
    }
    let Some(id) = message.remove("id") else {
        return FromClient::Other;
    };
    *fields = ProtocolFields::of(&params);
    match &*method {
        "tools/list" => FromClient::ToolsList { id },
        "tools/call" => FromClient::Call {
            id,
            tool: params.text("name").unwrap_or_default().to_owned(),
            args: params
                .get_mut("arguments")
                .map(Value::take)
                .unwrap_or_default(),
        },
        _ => FromClient::Other,
    }
}

/// Studio's message, as far as the proxy cares.
#[derive(Debug, PartialEq)]
pub(crate) enum FromStudio {
    /// Not a response.
    Other,
    /// The answer to one of the proxy's own requests.
    Own { id: AskId, reply: Reply },
    /// The answer to a client's request.
    Response { id: Value, failed: bool },
}

/// Only looks at the parts of a line that matter, because a screenshot can take megabytes.
pub(crate) fn read_studio(line: &[u8]) -> FromStudio {
    #[derive(Deserialize)]
    struct Message<'a> {
        #[serde(default, deserialize_with = "present")]
        id: Option<Value>,
        #[serde(borrow, default, deserialize_with = "present")]
        result: Option<&'a RawValue>,
        /// `null` counts as none.
        #[serde(borrow)]
        error: Option<&'a RawValue>,
    }
    #[derive(Deserialize)]
    struct Verdict {
        #[serde(default, rename = "isError")]
        is_error: Value,
    }

    let Ok(Message { id, result, error }) = serde_json::from_slice(line) else {
        return FromStudio::Other;
    };
    let Some(id) = id else {
        return FromStudio::Other;
    };
    if let Some(id) = AskId::read(&id) {
        let reply = match (error, result) {
            (Some(error), _) => Reply::failed(error.get()),
            (None, Some(result)) => Reply::of(result.get()),
            (None, None) => Reply::failed("upstream returned neither result nor error"),
        };
        return FromStudio::Own { id, reply };
    }
    let failed = match (error, result) {
        (Some(_), _) => true,
        (None, Some(result)) => serde_json::from_str(result.get())
            .is_ok_and(|Verdict { is_error }| is_error == Value::Bool(true)),
        (None, None) => return FromStudio::Other,
    };
    FromStudio::Response { id, failed }
}

/// Tells `null` from a field that isn't there.
fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

/// Studio's answer to one of the proxy's own tool calls.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Reply {
    pub(crate) ok: bool,
    /// The error, when it isn't `ok`.
    pub(crate) text: String,
    /// As Studio sent them.
    pub(crate) images: Vec<Value>,
}

impl Reply {
    pub(crate) fn failed(why: impl Into<String>) -> Self {
        Self {
            ok: false,
            text: why.into(),
            images: Vec::new(),
        }
    }

    /// Reads the `result` of a tool call.
    pub(crate) fn of(result: &str) -> Self {
        let mut result: Value = serde_json::from_str(result).unwrap_or_default();
        let ok = result.field("isError") != true;
        let mut texts = Vec::new();
        let mut images = Vec::new();
        let content = result.get_mut("content").and_then(Value::as_array_mut);
        for item in content.into_iter().flatten() {
            match item.text("type") {
                Some("image") => images.push(item.take()),
                Some("text") => texts.push(item.text("text").unwrap_or_default().to_owned()),
                _ => {}
            }
        }
        let mut text = texts.join("\n");
        if !ok && text.is_empty() {
            "tool returned isError=true".clone_into(&mut text);
        }
        Self { ok, text, images }
    }
}

/// A tool call of the proxy's own, as a line.
pub(crate) fn call(id: AskId, tool: &str, args: &Value, fields: Option<&ProtocolFields>) -> String {
    let params = match fields {
        Some(ProtocolFields(meta)) => json!({ "name": tool, "arguments": args, "_meta": meta }),
        None => json!({ "name": tool, "arguments": args }),
    };
    json!({ "jsonrpc": "2.0", "id": id.to_string(), "method": "tools/call", "params": params })
        .to_string()
}

/// The answer to a client's request, as a line.
pub(crate) fn response(id: &Value, result: &Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string()
}

/// A tool's result with only `text` in it.
pub(crate) fn text_result(text: &str, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

/// Changes the list at `result.<name>` of a response. A line without one stays as it is.
pub(crate) fn change_list(
    line: &mut Vec<u8>,
    name: &str,
    change: impl FnOnce(&mut Vec<Value>),
) -> serde_json::Result<()> {
    let mut message: Value = serde_json::from_slice(line)?;
    let list = message.pointer_mut(&format!("/result/{name}"));
    if let Some(list) = list.and_then(Value::as_array_mut) {
        change(list);
        *line = serde_json::to_vec(&message)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_proxy_takes_only_the_protocol_fields_from_the_last_request() {
        let mut fields = None;
        let modern = json!({ "id": 1, "method": "tools/list", "params": { "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": { "name": "c" },
            "io.modelcontextprotocol/clientCapabilities": { "elicitation": {} },
            "progressToken": 7,
        } } });
        let mut read = |message: Value| {
            read_client(message.to_string().as_bytes(), &mut fields);
            let line = call(AskId(1), "t", &json!({}), fields.as_ref());
            let line: Value = serde_json::from_str(&line).unwrap();
            line["params"].get("_meta").cloned()
        };
        let wanted = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": { "name": "c" },
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        assert_eq!(read(modern).as_ref(), Some(&wanted));
        // Neither a notification nor a response says anything about the protocol.
        let cancel = json!({ "method": "notifications/cancelled", "params": { "requestId": 1 } });
        assert_eq!(read(cancel).as_ref(), Some(&wanted));
        assert_eq!(read(json!({ "id": 2, "result": {} })), Some(wanted));
        let old = json!({ "id": 3, "method": "initialize", "params": { "protocolVersion": "2024-11-05" } });
        assert_eq!(read(old), None);
    }

    #[test]
    fn a_response_is_told_from_everything_else() {
        let response = |id: Value, failed| FromStudio::Response { id, failed };
        for (line, wanted) in [
            (
                r#"{"id":1,"result":{"isError":false}}"#,
                response(1.into(), false),
            ),
            (
                r#"{"id":"a","result":{"isError":true}}"#,
                response("a".into(), true),
            ),
            (r#"{"id":1,"error":{"code":1}}"#, response(1.into(), true)),
            // Some servers always send both.
            (
                r#"{"id":1,"result":{},"error":null}"#,
                response(1.into(), false),
            ),
            // Whoever waits for it must still hear of it.
            (r#"{"id":1,"result":null}"#, response(1.into(), false)),
            (
                r#"{"id":1,"method":"sampling/createMessage"}"#,
                FromStudio::Other,
            ),
            (r#"{"method":"notifications/progress"}"#, FromStudio::Other),
            ("not json", FromStudio::Other),
        ] {
            assert_eq!(read_studio(line.as_bytes()), wanted, "{line}");
        }
        let own = read_studio(
            br#"{"id":"__sq_4","result":{"content":[{"type":"text","text":"a"},
            {"type":"image","data":"x"},{"type":"text","text":"b"}]}}"#,
        );
        let FromStudio::Own { id, reply } = own else {
            panic!("not the proxy's own: {own:?}");
        };
        assert_eq!((id, reply.ok, &*reply.text), (AskId(4), true, "a\nb"));
        assert_eq!(reply.images.len(), 1);
    }

    #[test]
    fn a_list_grows_and_everything_else_stays() {
        let line = r#"{"id":1,"result":{"tools":[{"name":"a"}],"next":null}}"#;
        let mut bytes = line.into();
        change_list(&mut bytes, "tools", |tools| tools.push(json!("b"))).unwrap();
        let wanted = r#"{"id":1,"result":{"tools":[{"name":"a"},"b"],"next":null}}"#;
        assert_eq!(String::from_utf8(bytes).unwrap(), wanted);

        let mut bytes = line.into();
        change_list(&mut bytes, "content", Vec::clear).unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), line);
    }
}
