//! The A2A operations.

use turul_a2a_types::wire::jsonrpc as methods;
use turul_rt_core::TaskClass;

/// One A2A operation, whatever the transport that asked for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Operation {
    SendMessage,
    SendStreamingMessage,
    GetTask,
    ListTasks,
    CancelTask,
    SubscribeToTask,
    CreatePushConfig,
    GetPushConfig,
    ListPushConfigs,
    DeletePushConfig,
    GetExtendedAgentCard,
    GetAgentCard,
}

impl Operation {
    /// The operation a JSON-RPC method names; `None` for any other method.
    #[must_use]
    pub fn from_jsonrpc_method(method: &str) -> Option<Self> {
        Some(match method {
            methods::SEND_MESSAGE => Self::SendMessage,
            methods::SEND_STREAMING_MESSAGE => Self::SendStreamingMessage,
            methods::GET_TASK => Self::GetTask,
            methods::LIST_TASKS => Self::ListTasks,
            methods::CANCEL_TASK => Self::CancelTask,
            methods::SUBSCRIBE_TO_TASK => Self::SubscribeToTask,
            methods::CREATE_TASK_PUSH_NOTIFICATION_CONFIG => Self::CreatePushConfig,
            methods::GET_TASK_PUSH_NOTIFICATION_CONFIG => Self::GetPushConfig,
            methods::LIST_TASK_PUSH_NOTIFICATION_CONFIGS => Self::ListPushConfigs,
            methods::DELETE_TASK_PUSH_NOTIFICATION_CONFIG => Self::DeletePushConfig,
            methods::GET_EXTENDED_AGENT_CARD => Self::GetExtendedAgentCard,
            _ => return None,
        })
    }

    /// The class the server's work for this operation runs in: a send is
    /// [`TaskClass::User`], everything that only reads or cancels is [`TaskClass::Control`].
    #[must_use]
    pub fn task_class(self) -> TaskClass {
        match self {
            Self::SendMessage | Self::SendStreamingMessage => TaskClass::User,
            Self::GetTask
            | Self::ListTasks
            | Self::CancelTask
            | Self::SubscribeToTask
            | Self::CreatePushConfig
            | Self::GetPushConfig
            | Self::ListPushConfigs
            | Self::DeletePushConfig
            | Self::GetExtendedAgentCard
            | Self::GetAgentCard => TaskClass::Control,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_operation_has_the_class_of_the_table() {
        for operation in [Operation::SendMessage, Operation::SendStreamingMessage] {
            assert_eq!(operation.task_class(), TaskClass::User, "{operation:?}");
        }
        for operation in [
            Operation::GetTask,
            Operation::ListTasks,
            Operation::CancelTask,
            Operation::SubscribeToTask,
            Operation::CreatePushConfig,
            Operation::GetPushConfig,
            Operation::ListPushConfigs,
            Operation::DeletePushConfig,
            Operation::GetExtendedAgentCard,
            Operation::GetAgentCard,
        ] {
            assert_eq!(operation.task_class(), TaskClass::Control, "{operation:?}");
        }
    }
}
