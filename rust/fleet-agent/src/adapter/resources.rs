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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<u8>,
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
    /// Current Fleet cap, not measured utilization. Zero means original policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<u8>,
}

impl Request {
    pub fn cpu_level(&self) -> Option<u8> {
        match (self.resource, self.grant, self.cpu_percent) {
            (Resource::Cpu, Grant::LimitCpu, Some(n @ 1..=100)) => Some(n),
            (Resource::Cpu, Grant::RestoreCpu, None) => Some(0),
            _ => None,
        }
    }
}

impl Issue {
    pub fn plan_cpu(&mut self, percent: u8) -> Result<(), String> {
        if percent > 100 {
            return Err("Use 1–100% of one core, or 0 to restore".into());
        }
        let current = self.cpu_percent.ok_or("No CPU control granted")?;
        if current == percent {
            return Err("CPU budget already set".into());
        }
        let request = self.preview.as_mut().ok_or("No CPU preview")?;
        if percent == 0 {
            request.grant = Grant::RestoreCpu;
            request.cpu_percent = None;
            self.effect = "Restore the original CPU policy. The deadline stays in effect.".into();
        } else {
            request.grant = Grant::LimitCpu;
            request.cpu_percent = Some(percent);
            self.effect =
                format!("Cap this job and its children at {percent}% of one core in total.");
        }
        Ok(())
    }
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
        "name": NAMES[0], "description":"Inspect CPU, GPU, capture storage or agent-cache. For an opted-in CPU job, cpuPercent is the current cap, not usage. Request a preview with cpuPercent 1–100 (% of one core), or 0 to restore. A null preview means observation only.",
        "inputSchema":{"type":"object","additionalProperties":false,"properties":{"resource":resource,
            "cpuPercent":{"type":"integer","minimum":0,"maximum":100}},"required":["resource"]}
    }, {
        "name": NAMES[1], "description":"Apply one approved Fleet preview. Keep its requestId for retries. Only verified status confirms a change.",
        "inputSchema":{"type":"object","additionalProperties":false,"properties":{
            "resource":resource,"target":{"type":"string"},"expectedRevision":{"type":"string"},"requestId":id,
            "cpuPercent":{"type":"integer","minimum":1,"maximum":100},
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
        #[serde(rename = "cpuPercent")]
        cpu_percent: Option<u8>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Lookup {
        request_id: String,
    }
    let invalid = |e: serde_json::Error| format!("Invalid Fleet request: {e}");
    match name {
        "fleet_inspect" => {
            let input: Inspect = serde_json::from_value(args).map_err(invalid)?;
            let mut issue = service.inspect(input.resource)?;
            if let Some(percent) = input.cpu_percent {
                issue.plan_cpu(percent)?;
            }
            Ok(json!(issue))
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_job_can_be_retuned_without_restoring_or_changing_target() {
        let mut issue = Issue {
            resource: Resource::Cpu,
            title: "job".into(),
            reading: "12% CPU".into(),
            cause: String::new(),
            effect: String::new(),
            cpu_percent: Some(37),
            preview: Some(Request {
                resource: Resource::Cpu,
                target: "job-1".into(),
                expected_revision: "4".into(),
                grant: Grant::RestoreCpu,
                cpu_percent: None,
                request_id: "proposal".into(),
                confirm: false,
            }),
        };
        for level in [1, 38, 100, 0] {
            issue.plan_cpu(level).unwrap();
            let plan = issue.preview.as_ref().unwrap();
            assert_eq!(plan.cpu_level(), Some(level));
            assert_eq!(plan.target, "job-1");
            assert_eq!(plan.expected_revision, "4");
            assert!(!plan.confirm);
            assert_eq!(issue.cpu_percent, Some(37));
        }
        assert!(issue.plan_cpu(37).is_err());
        assert!(issue.plan_cpu(101).is_err());
        issue.cpu_percent = None;
        assert!(issue.plan_cpu(50).is_err());
    }
}
