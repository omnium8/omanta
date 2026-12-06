//! An agent over ACP, the Agent Client Protocol: JSON-RPC 2.0 on stdio. ACP
//! has no system prompt, so the first prompt of a conversation carries the
//! voice rules.

use std::collections::{HashMap, VecDeque};

use serde_json::{json, Value};

use super::{always_key, file_name, first_string, short, Act, Choice, Choices, Choosable, Event, Link, Setting};
use crate::speech::VOICE_PROMPT;

/// What an answer to one of our calls is for.
enum Pending {
    Initialize,
    Authenticate,
    Load,
    New,
    Prompt,
    /// A change of model or effort; the state before it, to go back to if refused.
    Set { models: Value, options: Value },
}

pub struct Acp {
    serve: Vec<String>,
    cwd: String,
    session: Option<String>,
    loading: bool,
    primed: bool,
    /// The login methods the agent offered in `initialize`.
    auth_methods: Vec<String>,
    /// `authenticate` was tried for this process, so a second refusal is final.
    tried_auth: bool,
    ready: bool,
    in_flight: bool,
    next_id: i64,
    calls: HashMap<i64, Pending>,
    queue: VecDeque<String>,
    /// Our id -> the request's JSON-RPC id and its options.
    asked: HashMap<String, (Value, Vec<Value>)>,
    /// Our id -> the request's id, the form's one field, whether it takes a list.
    questions: HashMap<String, (Value, String, bool)>,
    /// The latest `models` and `configOptions` the agent sent.
    models: Value,
    options: Value,
    outbox: Vec<String>,
}

/// An ACP tool call as an `Act`.
pub fn act(u: &Value) -> Act {
    let kind = u["kind"].as_str().unwrap_or("");
    let mut title = u["title"].as_str().unwrap_or("").trim().to_string();
    let raw = &u["rawInput"];
    let path = u["locations"]
        .as_array()
        .and_then(|l| l.iter().find_map(|x| x["path"].as_str().filter(|p| !p.is_empty())))
        .map(str::to_string)
        .unwrap_or_else(|| first_string(raw, &["path", "file_path"]));
    match kind {
        "execute" => {
            if let Some(t) = title.strip_prefix("$ ") {
                title = t.to_string();
            }
            let d = raw["description"].as_str().unwrap_or("");
            let what = if !d.is_empty() { d.to_string() } else if !title.is_empty() { title } else { raw["command"].as_str().unwrap_or("").to_string() };
            Act::new("run", short(&what, 60))
        }
        "read" | "edit" | "delete" => {
            let verb = match kind {
                "read" => "read",
                "edit" => "edit",
                _ => "delete",
            };
            let what = if !path.is_empty() {
                file_name(&path)
            } else if title.eq_ignore_ascii_case(kind) {
                String::new()
            } else {
                short(&title, 60)
            };
            Act::new(verb, what)
        }
        "search" => Act::new("search", short(&title, 50)),
        "fetch" => Act::new("web", short(&title, 50)),
        "think" => Act::new("plan", ""),
        _ => by_name(&title, raw, &path).unwrap_or_else(|| Act::new("tool", short(if title.is_empty() { kind } else { &title }, 60))),
    }
}

/// Some agents (Grok) send no kind, only a tool name like `read_file` or
/// `run_terminal_command`: read what it does from the name.
fn by_name(title: &str, raw: &Value, path: &str) -> Option<Act> {
    let name = title.to_lowercase();
    let file = || if path.is_empty() { String::new() } else { file_name(path) };
    let has = |words: &[&str]| words.iter().any(|w| name.contains(w));
    if has(&["terminal", "command", "shell", "bash", "exec"]) {
        let c = first_string(raw, &["description", "command", "cmd"]);
        return Some(Act::new("run", short(&c, 60)));
    }
    if has(&["delete", "remove"]) {
        return Some(Act::new("delete", file()));
    }
    if has(&["edit", "replace", "patch", "str_replace"]) {
        return Some(Act::new("edit", file()));
    }
    if has(&["write", "create_file"]) {
        return Some(Act::new("write", file()));
    }
    if has(&["read", "view", "cat"]) {
        return Some(Act::new("read", file()));
    }
    if has(&["web", "fetch", "browse"]) {
        return Some(Act::new("web", short(&first_string(raw, &["query", "url"]), 50)));
    }
    if has(&["search", "grep", "glob", "find", "list"]) {
        return Some(Act::new("search", short(&first_string(raw, &["pattern", "query", "path"]), 50)));
    }
    None
}

/// What an error says went wrong: its data's details or message when it has
/// them (Cursor puts "run 'agent login' first" there), on one line.
pub fn reason(error: &Value) -> String {
    for text in [&error["data"]["details"], &error["data"]["message"], &error["message"]] {
        let t = text.as_str().unwrap_or("").trim();
        if !t.is_empty() {
            return t.split_whitespace().collect::<Vec<_>>().join(" ");
        }
    }
    String::new()
}

/// Whether an error asks for a login, as ACP's -32000 "Authentication required" does.
fn wants_auth(error: &Value) -> bool {
    error["code"] == -32000 || reason(error).to_lowercase().contains("auth")
}

impl Acp {
    pub fn new(serve: Vec<String>) -> Acp {
        Acp {
            serve,
            cwd: String::new(),
            session: None,
            loading: false,
            primed: false,
            auth_methods: Vec::new(),
            tried_auth: false,
            ready: false,
            in_flight: false,
            next_id: 0,
            calls: HashMap::new(),
            queue: VecDeque::new(),
            asked: HashMap::new(),
            questions: HashMap::new(),
            models: Value::Null,
            options: Value::Null,
            outbox: Vec::new(),
        }
    }

    fn send(&mut self, mut v: Value) {
        v["jsonrpc"] = json!("2.0");
        self.outbox.push(v.to_string());
    }

    fn call(&mut self, method: &str, params: Value, pending: Pending) {
        self.next_id += 1;
        let id = self.next_id;
        self.calls.insert(id, pending);
        self.send(json!({"id": id, "method": method, "params": params}));
    }

    fn reply(&mut self, id: Value, result: Value) {
        self.send(json!({"id": id, "result": result}));
    }

    fn new_session(&mut self) {
        let params = json!({"cwd": self.cwd, "mcpServers": []});
        self.call("session/new", params, Pending::New);
    }

    fn become_ready(&mut self, out: &mut Vec<Event>) {
        self.ready = true;
        out.push(Event::Ready);
        self.next();
    }

    fn next(&mut self) {
        if !self.ready || self.in_flight {
            return;
        }
        let Some(text) = self.queue.pop_front() else { return };
        self.in_flight = true;
        let said = if self.primed { text } else { format!("({VOICE_PROMPT})\n\n{text}") };
        self.primed = true;
        let params = json!({"sessionId": self.session, "prompt": [{"type": "text", "text": said}]});
        self.call("session/prompt", params, Pending::Prompt);
    }

    fn answered(&mut self, pending: Pending, result: &Value, error: &Value) -> Vec<Event> {
        let mut out = Vec::new();
        let failed = !error.is_null();
        out.extend(self.learn(&result["models"], &result["configOptions"]));
        match pending {
            Pending::Initialize => {
                self.auth_methods = result["authMethods"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|m| m["id"].as_str().map(str::to_string)).collect())
                    .unwrap_or_default();
                if failed {
                    out.push(Event::Failed(reason(error)));
                } else if let Some(id) = self.session.clone() {
                    self.loading = true;
                    let params = json!({"sessionId": id, "cwd": self.cwd, "mcpServers": []});
                    self.call("session/load", params, Pending::Load);
                } else {
                    self.new_session();
                }
            }
            Pending::Load => {
                self.loading = false;
                if failed {
                    self.session = None;
                    self.primed = false;
                    out.push(Event::ResumeFailed);
                    self.new_session();
                } else {
                    self.become_ready(&mut out);
                }
            }
            Pending::New => match result["sessionId"].as_str().filter(|s| !s.is_empty()) {
                Some(id) => {
                    self.session = Some(id.to_string());
                    out.push(Event::Session(id.to_string()));
                    self.become_ready(&mut out);
                }
                // A login made in the agent's own TUI still has to be picked up
                // with `authenticate`; then the session is asked for once more.
                None if !self.tried_auth && !self.auth_methods.is_empty() && wants_auth(error) => {
                    self.tried_auth = true;
                    let method = self.auth_methods[0].clone();
                    self.call("authenticate", json!({"methodId": method}), Pending::Authenticate);
                }
                None => out.push(Event::Failed(reason(error))),
            },
            Pending::Authenticate => {
                if failed {
                    out.push(Event::Failed(reason(error)));
                } else {
                    self.new_session();
                }
            }
            Pending::Set { models, options } => {
                if failed {
                    self.models = models;
                    self.options = options;
                    out.extend(self.learned());
                    out.push(Event::Note(format!("The agent did not make the change: {}", reason(error))));
                }
            }
            Pending::Prompt => {
                self.in_flight = false;
                out.push(Event::Done {
                    error: failed.then(|| reason(error)),
                    cancelled: result["stopReason"] == "cancelled",
                });
                self.next();
            }
        }
        out
    }

    /// Keeps new `models` or `configOptions`, and tells what changed.
    fn learn(&mut self, models: &Value, options: &Value) -> Vec<Event> {
        let mut changed = false;
        if models.is_object() {
            self.models = models.clone();
            changed = true;
        }
        if options.is_array() {
            self.options = options.clone();
            changed = true;
        }
        if changed {
            self.learned()
        } else {
            vec![]
        }
    }

    /// The label and the choices, from what the agent sent last.
    fn learned(&self) -> Vec<Event> {
        let mut out: Vec<Event> = model_label(&self.models, &self.options).map(Event::Model).into_iter().collect();
        out.push(Event::Choices(choices(&self.models, &self.options)));
        out
    }

    fn update(&mut self, u: &Value) -> Vec<Event> {
        match u["sessionUpdate"].as_str().unwrap_or("") {
            "agent_message_chunk" => {
                let c = &u["content"];
                let t = c["text"].as_str().unwrap_or("");
                // Copilot's note of a file it changed, sent as reply text: not for reading out.
                let notice = t.trim().starts_with("Info: /") && !t.trim().contains(' ');
                if c["type"] == "text" && !notice {
                    vec![Event::Text(t.to_string())]
                } else {
                    vec![]
                }
            }
            "tool_call" => vec![Event::Working, Event::Step(act(u))],
            "agent_thought_chunk" => vec![Event::Thinking],
            "config_option_update" => self.learn(&Value::Null, &u["configOptions"]),
            _ => vec![],
        }
    }
}

/// The config option for the model or the effort, if the agent has one.
fn config_option(options: &Value, what: Choosable) -> Option<&Value> {
    let (category, ids): (&str, &[&str]) = match what {
        Choosable::Model => ("model", &["model"]),
        Choosable::Effort => ("thought_level", &["effort", "reasoning_effort", "thought_level", "thinking_level", "thinking"]),
    };
    let list = options.as_array()?;
    list.iter().find(|o| o["category"] == category).or_else(|| list.iter().find(|o| ids.iter().any(|i| o["id"] == *i)))
}

/// An option's values, with the values in groups taken out of their groups.
fn option_choices(option: &Value) -> Vec<Choice> {
    let mut out = Vec::new();
    for o in option["options"].as_array().into_iter().flatten() {
        let inner = o["options"].as_array().map(|l| l.iter().collect::<Vec<_>>()).unwrap_or_else(|| vec![o]);
        for c in inner {
            if let Some(value) = c["value"].as_str() {
                let name = c["name"].as_str().filter(|n| !n.is_empty()).unwrap_or(value);
                out.push(Choice { value: value.to_string(), name: name.to_string() });
            }
        }
    }
    out
}

/// What the user can choose: from `configOptions`, else the model from `models`.
fn choices(models: &Value, options: &Value) -> Choices {
    let setting = |o: &Value| Setting {
        id: o["id"].as_str().unwrap_or("").to_string(),
        current: o["currentValue"].as_str().unwrap_or("").to_string(),
        choices: option_choices(o),
    };
    let listed: Vec<Choice> = models["availableModels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let value = m["modelId"].as_str()?;
            let name = m["name"].as_str().filter(|n| !n.is_empty()).unwrap_or(value);
            Some(Choice { value: value.to_string(), name: name.to_string() })
        })
        .collect();
    let model = config_option(options, Choosable::Model).map(setting).filter(|s| !s.id.is_empty()).or_else(|| {
        (!listed.is_empty()).then(|| Setting { id: String::new(), current: models["currentModelId"].as_str().unwrap_or("").to_string(), choices: listed })
    });
    let effort = config_option(options, Choosable::Effort).map(setting).filter(|s| !s.id.is_empty() && !s.choices.is_empty());
    Choices { model, effort }
}

/// The session's model and effort, like "grok 4.6 · high", from ACP's
/// `configOptions`, or `models` (with Grok's and Cursor's effort in it).
fn model_label(models: &Value, options: &Value) -> Option<String> {
    let model_option = config_option(options, Choosable::Model);
    let current = model_option.and_then(|o| o["currentValue"].as_str()).or_else(|| models["currentModelId"].as_str());
    let entry = current.and_then(|c| models["availableModels"].as_array()?.iter().find(|m| m["modelId"] == c));
    // Cursor puts settings in the id: "gpt-5[effort=high,fast=true]".
    let (bare, settings) = match current {
        Some(c) => match c.split_once('[') {
            Some((b, rest)) => (b, rest.trim_end_matches(']')),
            None => (c, ""),
        },
        None => ("", ""),
    };
    let named = model_option.and_then(|o| option_choices(o).into_iter().find(|c| Some(c.value.as_str()) == current)).map(|c| c.name);
    let model = named.or_else(|| entry.and_then(|m| m["name"].as_str()).map(str::to_string)).or_else(|| (!bare.is_empty()).then(|| bare.to_string()))?;
    let effort = config_option(options, Choosable::Effort)
        .and_then(|o| o["currentValue"].as_str().map(str::to_string))
        .or_else(|| entry.and_then(|m| m["_meta"]["reasoningEffort"].as_str().map(str::to_string)))
        .or_else(|| settings.split(',').find_map(|kv| kv.split_once('=').filter(|(k, _)| k.ends_with("effort")).map(|(_, v)| v.to_string())));
    let mut label = model.to_lowercase();
    if let Some(e) = effort.filter(|e| !e.is_empty()) {
        label.push_str(" · ");
        label.push_str(&e.to_lowercase());
    }
    Some(label)
}

impl Link for Acp {
    fn arguments(&self, _resume: Option<&str>) -> Vec<String> {
        self.serve.clone()
    }

    fn open(&mut self, resume: Option<&str>, cwd: &str) -> Vec<Event> {
        self.cwd = cwd.to_string();
        self.session = resume.map(str::to_string);
        self.primed = resume.is_some();
        let capabilities = json!({
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            // Forms, for questions: without them some agents ask as a permission request.
            "elicitation": {"form": {}}
        });
        self.call("initialize", json!({"protocolVersion": 1, "clientCapabilities": capabilities}), Pending::Initialize);
        vec![]
    }

    fn prompt(&mut self, text: &str) {
        self.queue.push_back(text.to_string());
        self.next();
    }

    fn cancel(&mut self) {
        self.queue.clear();
        if let Some(id) = self.session.clone() {
            self.send(json!({"method": "session/cancel", "params": {"sessionId": id}}));
        }
    }

    fn answer(&mut self, id: &str, allow: bool, always: bool, _instead: Option<&str>) {
        let Some((rpc_id, options)) = self.asked.remove(id) else { return };
        let want: &[&str] = match (allow, always) {
            (true, true) => &["allow_always", "allow_once"],
            (true, false) => &["allow_once", "allow_always"],
            _ => &["reject_once", "reject_always"],
        };
        let pick = want.iter().find_map(|k| options.iter().find(|o| o["kind"] == *k));
        let outcome = match pick {
            Some(o) => json!({"outcome": "selected", "optionId": o["optionId"]}),
            None => json!({"outcome": "cancelled"}),
        };
        self.reply(rpc_id, json!({"outcome": outcome}));
    }

    fn answer_question(&mut self, id: &str, answer: &str) {
        let Some((rpc_id, field, many)) = self.questions.remove(id) else { return };
        if answer.is_empty() {
            self.reply(rpc_id, json!({"action": "decline"}));
            return;
        }
        let value = if many { json!([answer]) } else { json!(answer) };
        self.reply(rpc_id, json!({"action": "accept", "content": {field: value}}));
    }

    fn read(&mut self, line: &str) -> Vec<Event> {
        let Ok(ev) = serde_json::from_str::<Value>(line) else { return vec![] };
        let method = ev["method"].as_str().unwrap_or("");
        let id = ev.get("id").cloned();
        // An answer to one of our calls.
        if method.is_empty() {
            if let Some(pending) = id.as_ref().and_then(Value::as_i64).and_then(|i| self.calls.remove(&i)) {
                return self.answered(pending, &ev["result"], &ev["error"]);
            }
            return vec![];
        }
        let params = &ev["params"];
        match (method, id) {
            ("_x.ai/models/update", _) => self.learn(params, &Value::Null),
            ("session/update", _) => {
                if self.loading {
                    vec![]
                } else {
                    self.update(&params["update"])
                }
            }
            ("session/request_permission", Some(rpc_id)) => {
                let call = &params["toolCall"];
                let ours = format!("p{rpc_id}");
                let raw = &call["rawInput"];
                let key = if call["kind"] == "execute" && raw.get("command").is_some() {
                    always_key("Bash", raw["command"].as_str().unwrap_or(""))
                } else {
                    format!("acp:{}", call["kind"].as_str().unwrap_or(""))
                };
                let detail = first_string(raw, &["command", "path", "file_path", "url"]);
                self.asked.insert(ours.clone(), (rpc_id, params["options"].as_array().cloned().unwrap_or_default()));
                vec![Event::Ask { id: ours, act: act(call), detail, key }]
            }
            ("elicitation/create", Some(rpc_id)) => {
                // One answer in words is something to say; anything else is declined.
                let fields = params["requestedSchema"]["properties"].as_object().cloned().unwrap_or_default();
                let mode_ok = params["mode"].as_str().unwrap_or("form") == "form";
                let single = (fields.len() == 1).then(|| fields.iter().next().map(|(k, v)| (k.clone(), v.clone()))).flatten();
                let Some((name, field)) = single.filter(|_| mode_ok) else {
                    self.reply(rpc_id, json!({"action": "decline"}));
                    return vec![];
                };
                let many = field["type"] == "array";
                let value = if many { field["items"].clone() } else { field };
                if value["type"] != "string" {
                    self.reply(rpc_id, json!({"action": "decline"}));
                    return vec![];
                }
                let choices = value["enum"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|c| c.as_str().map(str::to_string)).collect())
                    .unwrap_or_default();
                let ours = format!("q{rpc_id}");
                self.questions.insert(ours.clone(), (rpc_id, name, many));
                vec![Event::Question { id: ours, text: params["message"].as_str().unwrap_or("").to_string(), choices }]
            }
            (_, Some(rpc_id)) => {
                // fs/… and terminal/…, which we said we do not offer.
                let message = format!("{method} is not supported");
                self.send(json!({"id": rpc_id, "error": {"code": -32601, "message": message}}));
                vec![]
            }
            _ => vec![],
        }
    }

    fn drain(&mut self) -> Vec<String> {
        std::mem::take(&mut self.outbox)
    }

    fn choose(&mut self, what: Choosable, value: &str) -> Vec<Event> {
        let Some(session) = self.session.clone() else { return vec![] };
        let Some(setting) = choices(&self.models, &self.options).get(what).cloned() else { return vec![] };
        let before = Pending::Set { models: self.models.clone(), options: self.options.clone() };
        if setting.id.is_empty() {
            self.models["currentModelId"] = json!(value);
            self.call("session/set_model", json!({"sessionId": session, "modelId": value}), before);
        } else {
            // Shown at once; the agent's answer has the options as they are then.
            if let Some(o) = self.options.as_array_mut().and_then(|l| l.iter_mut().find(|o| o["id"] == setting.id.as_str())) {
                o["currentValue"] = json!(value);
            }
            self.call("session/set_config_option", json!({"sessionId": session, "configId": setting.id, "value": value}), before);
        }
        self.learned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_models() {
        let grok = json!({"currentModelId": "grok-4.6", "availableModels": [{"modelId": "grok-4.6", "name": "Grok 4.6", "_meta": {"reasoningEffort": "high"}}]});
        assert_eq!(model_label(&grok, &Value::Null).as_deref(), Some("grok 4.6 · high"));
        let cursor = json!({"currentModelId": "gpt-5.6[effort=medium,fast=true]", "availableModels": [{"modelId": "gpt-5.6[effort=medium,fast=true]", "name": "gpt-5.6"}]});
        assert_eq!(model_label(&cursor, &Value::Null).as_deref(), Some("gpt-5.6 · medium"));
        let auto = json!({"currentModelId": "default[]", "availableModels": [{"modelId": "default[]", "name": "Auto"}]});
        assert_eq!(model_label(&auto, &Value::Null).as_deref(), Some("auto"));
        let options = json!([{"category": "model", "currentValue": "m1", "options": [{"value": "m1", "name": "Sonic"}]}, {"category": "thought_level", "currentValue": "low"}]);
        assert_eq!(model_label(&Value::Null, &options).as_deref(), Some("sonic · low"));
        assert_eq!(model_label(&Value::Null, &Value::Null), None);
    }

    #[test]
    fn options_win_over_models_in_the_label() {
        // Grok sends both; after a change of effort only the options are new.
        let models = json!({"currentModelId": "grok-4.6", "availableModels": [{"modelId": "grok-4.6", "name": "Grok 4.6", "_meta": {"reasoningEffort": "high"}}, {"modelId": "grok-4.7", "name": "Grok 4.7"}]});
        let options = json!([{"id": "model", "category": "model", "currentValue": "grok-4.7", "options": [{"value": "grok-4.6", "name": "Grok 4.6"}, {"value": "grok-4.7", "name": "Grok 4.7"}]}, {"id": "reasoning_effort", "category": "thought_level", "currentValue": "low", "options": [{"value": "low", "name": "Low"}]}]);
        assert_eq!(model_label(&models, &options).as_deref(), Some("grok 4.7 · low"));
        // Cursor: the effort is in the id of the model option.
        let cursor = json!([{"id": "model", "category": "model", "currentValue": "gpt-5.6[effort=high]", "options": [{"value": "gpt-5.6[effort=high]", "name": "gpt-5.6"}]}]);
        assert_eq!(model_label(&Value::Null, &cursor).as_deref(), Some("gpt-5.6 · high"));
    }

    #[test]
    fn reads_choices() {
        let grouped = json!([
            {"id": "model", "category": "model", "currentValue": "b", "options": [{"group": "x", "name": "X", "options": [{"value": "a", "name": "A"}, {"value": "b"}]}]},
            {"id": "effort", "currentValue": "low", "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]},
            {"id": "mode", "category": "mode", "currentValue": "build", "options": [{"value": "build"}]}
        ]);
        let c = choices(&Value::Null, &grouped);
        let model = c.model.unwrap();
        assert_eq!((model.id.as_str(), model.current.as_str(), model.choices.len()), ("model", "b", 2));
        assert_eq!(model.choices[1], Choice { value: "b".into(), name: "b".into() });
        assert_eq!(c.effort.unwrap().current_name(), "Low");
        // Only `models`: the model is set with session/set_model, and there is no effort.
        let models = json!({"currentModelId": "m1", "availableModels": [{"modelId": "m1", "name": "One"}, {"modelId": "m2", "name": "Two"}]});
        let c = choices(&models, &Value::Null);
        assert_eq!(c.model.as_ref().map(|m| (m.id.as_str(), m.current_name())), Some(("", "One".to_string())));
        assert!(c.effort.is_none());
        assert_eq!(choices(&Value::Null, &Value::Null), Choices::default());
    }

    fn ready(a: &mut Acp, session: &str) -> Vec<Event> {
        a.open(None, "/home/x");
        a.read(r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#);
        a.drain();
        a.read(session)
    }

    #[test]
    fn changes_model_and_effort() {
        let mut a = Acp::new(vec![]);
        let ev = ready(&mut a, r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s","configOptions":[{"id":"model","category":"model","currentValue":"a","options":[{"value":"a","name":"A"},{"value":"b","name":"B"}]},{"id":"effort","category":"thought_level","currentValue":"low","options":[{"value":"low"},{"value":"high"}]}]}}"#);
        assert_eq!(ev[0], Event::Model("a · low".into()));
        assert!(matches!(&ev[1], Event::Choices(c) if c.model.is_some() && c.effort.is_some()));

        let ev = a.choose(Choosable::Model, "b");
        assert_eq!(ev[0], Event::Model("b · low".into()));
        let sent = last(&mut a);
        assert_eq!(sent["method"], "session/set_config_option");
        assert_eq!(sent["params"], json!({"sessionId": "s", "configId": "model", "value": "b"}));

        // Refused: back to what it was, and the user hears why.
        let ev = a.read(&format!(r#"{{"jsonrpc":"2.0","id":{},"error":{{"code":-32602,"message":"no such model"}}}}"#, sent["id"]));
        assert_eq!(ev[0], Event::Model("a · low".into()));
        assert_eq!(ev.last(), Some(&Event::Note("The agent did not make the change: no such model".into())));

        a.choose(Choosable::Effort, "high");
        assert_eq!(last(&mut a)["params"]["configId"], "effort");
    }

    #[test]
    fn changes_model_with_set_model() {
        let mut a = Acp::new(vec![]);
        ready(&mut a, r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s","models":{"currentModelId":"m1","availableModels":[{"modelId":"m1","name":"One"},{"modelId":"m2","name":"Two"}]}}}"#);
        let ev = a.choose(Choosable::Model, "m2");
        assert_eq!(ev[0], Event::Model("two".into()));
        let sent = last(&mut a);
        assert_eq!(sent["method"], "session/set_model");
        assert_eq!(sent["params"], json!({"sessionId": "s", "modelId": "m2"}));
        // Nothing to choose: nothing is sent.
        assert!(a.choose(Choosable::Effort, "high").is_empty());
        assert!(a.drain().is_empty());
    }

    fn last(a: &mut Acp) -> Value {
        serde_json::from_str(a.drain().last().unwrap()).unwrap()
    }

    #[test]
    fn opens_prompts_and_asks() {
        let mut a = Acp::new(vec!["acp".into()]);
        a.open(None, "/home/x");
        assert_eq!(last(&mut a)["method"], "initialize");
        a.prompt("hello"); // waits until the session exists
        a.read(r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#);
        assert_eq!(last(&mut a)["method"], "session/new");
        let ev = a.read(r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"abc"}}"#);
        assert_eq!(ev, vec![Event::Session("abc".into()), Event::Ready]);
        let sent = last(&mut a);
        assert_eq!(sent["method"], "session/prompt");
        let said = sent["params"]["prompt"][0]["text"].as_str().unwrap();
        assert!(said.starts_with("(You are in a voice conversation"));
        assert!(said.ends_with("hello"));

        let ev = a.read(r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"abc","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hi!"}}}}"#);
        assert_eq!(ev, vec![Event::Text("Hi!".into())]);

        let ev = a.read(r#"{"jsonrpc":"2.0","id":7,"method":"session/request_permission","params":{"sessionId":"abc","toolCall":{"kind":"execute","title":"$ npm test","rawInput":{"command":"npm test"}},"options":[{"optionId":"y","kind":"allow_once"},{"optionId":"Y","kind":"allow_always"},{"optionId":"n","kind":"reject_once"}]}}"#);
        let Event::Ask { id, act, .. } = &ev[0] else { panic!() };
        assert_eq!(act.verb, "run");
        a.answer(&id.clone(), true, true, None);
        let reply = last(&mut a);
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["result"]["outcome"]["optionId"], "Y");

        let ev = a.read(r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#);
        assert_eq!(ev, vec![Event::Done { error: None, cancelled: false }]);
    }

    #[test]
    fn refuses_client_methods() {
        let mut a = Acp::new(vec![]);
        a.read(r#"{"jsonrpc":"2.0","id":9,"method":"fs/read_text_file","params":{}}"#);
        assert_eq!(last(&mut a)["error"]["code"], -32601);
    }

    #[test]
    fn falls_back_to_a_new_session() {
        let mut a = Acp::new(vec![]);
        a.open(Some("old"), "/x");
        a.drain();
        a.read(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#);
        assert_eq!(last(&mut a)["method"], "session/load");
        let ev = a.read(r#"{"jsonrpc":"2.0","id":2,"error":{"code":-1,"message":"gone"}}"#);
        assert_eq!(ev, vec![Event::ResumeFailed]);
        assert_eq!(last(&mut a)["method"], "session/new");
    }

    #[test]
    fn authenticates_when_a_session_needs_a_login() {
        let mut a = Acp::new(vec![]);
        a.open(None, "/x");
        a.drain();
        a.read(r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"authMethods":[{"id":"cursor_login"}]}}"#);
        assert_eq!(last(&mut a)["method"], "session/new");
        let ev = a.read(r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"Authentication required"}}"#);
        assert!(ev.is_empty());
        let auth = last(&mut a);
        assert_eq!(auth["method"], "authenticate");
        assert_eq!(auth["params"]["methodId"], "cursor_login");
        a.read(r#"{"jsonrpc":"2.0","id":3,"result":{}}"#);
        assert_eq!(last(&mut a)["method"], "session/new");
        // A second refusal is final, with the agent's own words.
        let ev = a.read(r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32000,"message":"Authentication required","data":{"message":"Please run 'agent login' first."}}}"#);
        assert_eq!(ev, vec![Event::Failed("Please run 'agent login' first.".into())]);
    }

    #[test]
    fn labels_tool_calls() {
        assert_eq!(act(&json!({"kind":"read","title":"read"})), Act::new("read", ""));
        assert_eq!(act(&json!({"kind":"edit","locations":[{"path":"/a/b.rs"}]})), Act::new("edit", "b.rs"));
        assert_eq!(act(&json!({"kind":"other","title":"read_file","rawInput":{"path":"/w/hello.txt"}})), Act::new("read", "hello.txt"));
        assert_eq!(act(&json!({"title":"run_terminal_command","rawInput":{"command":"ls -la"}})), Act::new("run", "ls -la"));
    }
}
