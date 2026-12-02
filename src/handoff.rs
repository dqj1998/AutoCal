use serde_json::{Value, json};

/// Shell timeline entries are not necessarily part of the model's conversation.
/// Carry only structured verification facts, never command arguments or raw logs.
pub(crate) fn context(result: &Value) -> Value {
    let checks=result["checks"].as_array().into_iter().flatten().enumerate().map(|(index,check)| {
        json!({"check":index+1,
            "program":check["program"].as_str().and_then(|p|std::path::Path::new(p).file_name()).and_then(|p|p.to_str()),
            "exit":check["exit"],"expected_exit":check["expected_exit"],"tool_call_id":check["tool_call_id"]})
    }).collect::<Vec<_>>();
    json!({"run_id":result["run_id"],"session_id":result["session_id"],
        "status":result["status"],"reason":result["reason"],
        "verification_version":result["verification_version"],"stop_verified":result["stop_verified"],
        "checks":checks,"artifact_count":result["artifacts"].as_array().map_or(0,Vec::len)})
}

pub(crate) fn prompt(text: &str, result: &Value) -> String {
    format!(
        "AutoCal handoff evidence for this same original session (not a new task):\n{}\n\
        The registered checks above were executed independently by AutoCal after the previous assistant response. \
        Their recorded exit codes are actual tool evidence, not the assistant's claim. \
        A shell entry may be absent from your model-visible history; that does not mean these checks were not run. \
        Use the recorded status and existing task history when answering. Do not invent test names or case counts not established by that evidence/history. \
        Do not rerun or modify anything just to reconstruct this evidence.\n\nUser message:\n{}",
        context(result),
        text
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reports_external_check_results_without_forwarding_commands_paths_or_secrets() {
        let value = json!({"status":"SUCCEEDED","checks":[{"program":"/private/python3","args":["--token","secret"],
            "command":"sensitive command","directory":"/private/source","exit":0,"expected_exit":0,"tool_call_id":"msg_verified"}]});
        let text = prompt("Which test ran?", &value);
        assert!(
            text.contains("SUCCEEDED")
                && text.contains("msg_verified")
                && text.contains("\"exit\":0")
        );
        assert!(text.ends_with("Which test ran?"));
        for excluded in ["secret", "sensitive command", "/private"] {
            assert!(!text.contains(excluded));
        }
        assert!(
            context(&json!({"status":"FAILED","checks":[{"exit":1,"expected_exit":0}]}))["checks"]
                [0]["exit"]
                == 1
        );
    }
}
