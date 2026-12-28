//! The names of plans. Who approves a plan can say which one, and gets that
//! or an error, but never something else.

use rhizo_core::{hash, nixbase32};

use crate::{Opts, json_str};

/// Depends on everything that a plan does and where, but not on the order.
pub fn id(root: &str, mut steps: Vec<String>) -> String {
    let root = std::path::absolute(root).unwrap_or_else(|_| root.into());
    steps.push(format!("in {}", root.display()));
    steps.sort_unstable();
    let mut id = nixbase32::encode(&hash::sha256(steps.join("\n")));
    id.truncate(32);
    id
}

/// Whether the plan is the one that `--plan` asks for. Prints the error if not.
pub fn is_approved(o: &Opts, id: &str) -> bool {
    let Some(approved) = o.value("--plan").filter(|approved| *approved != id) else { return true };
    let message = format!("the plan is not {approved} any more but {id}, so nothing was done");
    if o.has("--json") {
        outln!(r#"{{"error":{{"code":"plan.changed","message":{}}}}}"#, json_str(&message));
    } else {
        eprintln!("rhizo: {message}");
    }
    false
}
