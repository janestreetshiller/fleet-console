//! The local Fleet tools are deliberately independent of the simulated task graph.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Resource {
    Storage,
    Cpu,
    Gpu,
    #[serde(rename = "agent-cache")]
    AgentCache,
}

impl Resource {
    pub const ALL: [Self; 4] = [Self::Storage, Self::Cpu, Self::Gpu, Self::AgentCache];
    pub fn name(self) -> &'static str {
        match self {
            Self::Storage => "storage",
            Self::Cpu => "cpu",
            Self::Gpu => "gpu",
            Self::AgentCache => "agent-cache",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Grant {
    DropCache,
    RestoreCache,
    LimitCpu,
    RestoreCpu,
    LimitGpu,
    RestoreGpu,
}

impl Grant {
    pub fn label(self) -> &'static str {
        match self {
            Self::DropCache => "Remove verified copy",
            Self::RestoreCache => "Rebuild copy",
            Self::LimitCpu => "Limit CPU time",
            Self::RestoreCpu => "Restore CPU time",
            Self::LimitGpu => "Limit frame rate",
            Self::RestoreGpu => "Restore frame rate",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Request {
    pub resource: Resource,
    pub target: String,
    pub expected_revision: String,
    pub grant: Grant,
    pub request_id: String,
    pub confirm: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    pub resource: Resource,
    pub title: String,
    pub reading: String,
    pub cause: String,
    pub effect: String,
    pub preview: Option<Request>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    pub app: String,
    pub agent: String,
    pub request: Request,
    pub timestamp_ms: u64,
    pub status: String,
    pub before: Option<String>,
    pub after: Option<String>,
    pub detail: String,
}

pub trait FleetActions {
    fn inspect(&self, resource: Resource) -> Result<Issue, String>;
    fn resolve(&self, request: Request) -> Result<Receipt, String>;
    fn result(&self, id: &str) -> Result<Receipt, String>;
}

pub const NAMES: [&str; 3] = ["fleet_inspect", "fleet_resolve", "fleet_result"];

pub fn tools() -> Value {
    let resource = json!({"type":"string", "enum":Resource::ALL});
    let id = json!({"type":"string","minLength":1,"maxLength":80,
        "description":"Use only ASCII letters, digits, underscores and hyphens."});
    json!([{
        "name": NAMES[0], "description":"Inspect CPU (including an opted-in agent run), GPU, capture storage or agent-cache (verified output copy). A null preview means observation only. No changes.",
        "annotations":{"readOnlyHint":true},
        "inputSchema":{"type":"object","additionalProperties":false,"properties":{"resource":resource},"required":["resource"]}
    }, {
        "name": NAMES[1], "description":"Apply one approved Fleet preview. Keep its requestId for retries. Only verified status confirms a change.",
        "inputSchema":{"type":"object","additionalProperties":false,"properties":{
            "resource":resource,"target":{"type":"string"},"expectedRevision":{"type":"string"},"requestId":id,
            "grant":{"type":"string","enum":["dropCache","restoreCache","limitCpu","restoreCpu","limitGpu","restoreGpu"]},"confirm":{"const":true,"type":"boolean"}},
            "required":["resource","target","expectedRevision","requestId","grant","confirm"]}
    }, {
        "name": NAMES[2], "description":"Read a saved Fleet action receipt by requestId; never runs the action.",
        "annotations":{"readOnlyHint":true},
        "inputSchema":{"type":"object","additionalProperties":false,"properties":{"requestId":id},"required":["requestId"]}
    }])
}

pub fn call(service: &impl FleetActions, name: &str, args: Value) -> Result<Value, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Inspect {
        resource: Resource,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Lookup {
        request_id: String,
    }
    let invalid = |e: serde_json::Error| format!("Invalid Fleet request: {e}");
    match name {
        "fleet_inspect" => Ok(json!(service.inspect(
            serde_json::from_value::<Inspect>(args)
                .map_err(invalid)?
                .resource
        )?)),
        "fleet_resolve" => Ok(json!(
            service.resolve(serde_json::from_value(args).map_err(invalid)?)?
        )),
        "fleet_result" => Ok(json!(service.result(
            &serde_json::from_value::<Lookup>(args)
                .map_err(invalid)?
                .request_id
        )?)),
        _ => Err("Unknown Fleet resource tool".into()),
    }
}
