//! Which operation a method and path name.

use ::http::Method;

use crate::operation::Operation;

/// What a request's method and path resolve to.
#[derive(Debug, PartialEq)]
pub(crate) enum Route {
    Matched(Target),
    /// The well-known agent card.
    AgentCard,
    /// The JSON-RPC endpoint.
    JsonRpc,
    /// Under `/tasks/`, but naming no operation for this method.
    InvalidTaskPath,
    MethodNotAllowed {
        allow: &'static str,
    },
    /// A tenant or task segment that does not decode to UTF-8.
    BadEncoding {
        parameter: &'static str,
    },
    NotFound,
}

/// An HTTP+JSON operation and the ids its path carries, percent-decoded.
#[derive(Debug, PartialEq)]
pub(crate) struct Target {
    pub(crate) operation: Operation,
    /// Empty for the default tenant.
    pub(crate) tenant: String,
    pub(crate) task_id: String,
    pub(crate) config_id: String,
}

const GET: &str = "GET,HEAD";
const POST: &str = "POST";
const TASK: &str = "GET,HEAD,POST,DELETE";

/// `HEAD` is answered wherever `GET` is.
fn is_get(method: &Method) -> bool {
    *method == Method::GET || *method == Method::HEAD
}

fn decode(segment: &str, parameter: &'static str) -> Result<String, Route> {
    percent_encoding::percent_decode_str(segment)
        .decode_utf8()
        .map(|decoded| decoded.into_owned())
        .map_err(|_| Route::BadEncoding { parameter })
}

pub(crate) fn find(method: &Method, path: &str) -> Route {
    resolve(method, path).unwrap_or_else(|route| route)
}

fn resolve(method: &Method, path: &str) -> Result<Route, Route> {
    let matched = |operation, tenant: String| {
        Route::Matched(Target {
            operation,
            tenant,
            task_id: String::new(),
            config_id: String::new(),
        })
    };
    let only = |wanted: bool, allow, route: Route| {
        if wanted {
            route
        } else {
            Route::MethodNotAllowed { allow }
        }
    };
    match path {
        "/.well-known/agent-card.json" => return Ok(only(is_get(method), GET, Route::AgentCard)),
        crate::jsonrpc::JSONRPC_PATH => {
            return Ok(only(*method == Method::POST, POST, Route::JsonRpc));
        }
        // v0.3 clients post JSON-RPC to the URL of the agent card.
        "/" if cfg!(feature = "compat-v03") => {
            return Ok(only(*method == Method::POST, POST, Route::JsonRpc));
        }
        _ => {}
    }

    let Some(rest) = path.strip_prefix('/') else {
        return Ok(Route::NotFound);
    };
    // A first segment that names an operation is never read as a tenant.
    let (tenant, rest) = match rest.split_once('/') {
        Some((first, rest)) if first != "tasks" => (Some(first), rest),
        _ => (None, rest),
    };
    let tenant = || decode(tenant.unwrap_or_default(), "tenant");

    Ok(match rest {
        "message:send" => only(
            *method == Method::POST,
            POST,
            matched(Operation::SendMessage, tenant()?),
        ),
        "message:stream" => only(
            *method == Method::POST,
            POST,
            matched(Operation::SendStreamingMessage, tenant()?),
        ),
        "tasks" => only(
            is_get(method),
            GET,
            matched(Operation::ListTasks, tenant()?),
        ),
        "extendedAgentCard" => only(
            is_get(method),
            GET,
            matched(Operation::GetExtendedAgentCard, tenant()?),
        ),
        _ => match rest.strip_prefix("tasks/") {
            Some(task) if !task.is_empty() => {
                if !is_get(method) && *method != Method::POST && *method != Method::DELETE {
                    return Ok(Route::MethodNotAllowed { allow: TASK });
                }
                let tenant = tenant()?;
                let parameter = "rest";
                task_target(method, tenant, &decode(task, parameter)?)
            }
            _ => Route::NotFound,
        },
    })
}

/// The part after `/tasks/`, already decoded.
fn task_target(method: &Method, tenant: String, path: &str) -> Route {
    let parts: Vec<&str> = path.strip_prefix('/').unwrap_or(path).split('/').collect();
    let get = is_get(method);
    let post = *method == Method::POST;
    let delete = *method == Method::DELETE;
    let (operation, task_id, config_id) = match parts.as_slice() {
        [segment] => {
            if let Some(id) = segment.strip_suffix(":cancel") {
                (post.then_some(Operation::CancelTask), id, "")
            } else if let Some(id) = segment.strip_suffix(":subscribe") {
                ((get || post).then_some(Operation::SubscribeToTask), id, "")
            } else {
                (get.then_some(Operation::GetTask), *segment, "")
            }
        }
        [task_id, "pushNotificationConfigs"] => {
            let operation = if get {
                Some(Operation::ListPushConfigs)
            } else {
                post.then_some(Operation::CreatePushConfig)
            };
            (operation, *task_id, "")
        }
        [task_id, "pushNotificationConfigs", config_id] => {
            let operation = if get {
                Some(Operation::GetPushConfig)
            } else {
                delete.then_some(Operation::DeletePushConfig)
            };
            (operation, *task_id, *config_id)
        }
        _ => (None, "", ""),
    };
    match operation {
        Some(operation) => Route::Matched(Target {
            operation,
            tenant,
            task_id: task_id.to_string(),
            config_id: config_id.to_string(),
        }),
        None => Route::InvalidTaskPath,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(method: Method, path: &str) -> (Operation, String, String, String) {
        match find(&method, path) {
            Route::Matched(t) => (t.operation, t.tenant, t.task_id, t.config_id),
            other => panic!("{method} {path}: {other:?}"),
        }
    }

    fn owned(s: &str) -> String {
        s.to_string()
    }

    #[test]
    fn a_task_path_carries_its_tenant_and_ids() {
        for (method, path, operation, tenant, task, config) in [
            (Method::GET, "/tasks/t1", Operation::GetTask, "", "t1", ""),
            (
                Method::GET,
                "/acme/tasks/t1",
                Operation::GetTask,
                "acme",
                "t1",
                "",
            ),
            (
                Method::POST,
                "/tasks/t1:cancel",
                Operation::CancelTask,
                "",
                "t1",
                "",
            ),
            (
                Method::GET,
                "/tasks/t1:subscribe",
                Operation::SubscribeToTask,
                "",
                "t1",
                "",
            ),
            (
                Method::POST,
                "/tasks/t1:subscribe",
                Operation::SubscribeToTask,
                "",
                "t1",
                "",
            ),
            (
                Method::GET,
                "/a%20b/tasks/t%2F1",
                Operation::GetTask,
                "a b",
                "t",
                "",
            ),
            (
                Method::DELETE,
                "/tasks/t1/pushNotificationConfigs/c1",
                Operation::DeletePushConfig,
                "",
                "t1",
                "c1",
            ),
        ] {
            // A decoded slash splits the task path, so that one names no operation.
            if path.contains("%2F") {
                assert!(!matches!(find(&method, path), Route::Matched(_)), "{path}");
                continue;
            }
            assert_eq!(
                target(method, path),
                (operation, owned(tenant), owned(task), owned(config)),
                "{path}"
            );
        }
    }

    #[test]
    fn what_names_no_operation_says_why() {
        assert_eq!(find(&Method::GET, "/nowhere"), Route::NotFound);
        assert_eq!(find(&Method::GET, "/tasks/"), Route::NotFound);
        assert_eq!(
            find(&Method::GET, "/message:send"),
            Route::MethodNotAllowed { allow: POST }
        );
        assert_eq!(
            find(&Method::PUT, "/tasks/t1"),
            Route::MethodNotAllowed { allow: TASK }
        );
        assert_eq!(
            find(&Method::GET, "/tasks/t1:unknown:x/y/z"),
            Route::InvalidTaskPath
        );
        assert_eq!(
            find(&Method::GET, "/tasks/%FF"),
            Route::BadEncoding { parameter: "rest" }
        );
        assert_eq!(
            find(&Method::GET, "/%FF/tasks"),
            Route::BadEncoding {
                parameter: "tenant"
            }
        );
    }

    #[test]
    fn head_is_answered_where_get_is() {
        assert_eq!(target(Method::HEAD, "/tasks").0, Operation::ListTasks);
        assert_eq!(
            find(&Method::HEAD, "/.well-known/agent-card.json"),
            Route::AgentCard
        );
    }
}
