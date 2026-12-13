#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    Text,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    Success,
    Internal,
    Usage,
    ToolError,
    Rejected,
    Transient,
    Unreachable,
    Unsupported,
    Interrupted,
}

impl Exit {
    pub(crate) fn code(self) -> u8 {
        match self {
            Exit::Success => 0,
            Exit::Internal => 1,
            Exit::Usage => 2,
            Exit::ToolError => 3,
            Exit::Rejected => 4,
            Exit::Transient => 5,
            Exit::Unreachable => 6,
            Exit::Unsupported => 7,
            Exit::Interrupted => 130,
        }
    }

    pub(crate) fn kind(self) -> &'static str {
        match self {
            Exit::Success => "success",
            Exit::Internal => "internal",
            Exit::Usage => "usage",
            Exit::ToolError => "tool_error",
            Exit::Rejected => "rejected",
            Exit::Transient => "transient",
            Exit::Unreachable => "unreachable",
            Exit::Unsupported => "unsupported",
            Exit::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) exit: Exit,
    pub(crate) code: Option<i32>,
    pub(crate) message: String,
}

impl Failure {
    pub(crate) fn new(exit: Exit, code: Option<i32>, message: impl Into<String>) -> Self {
        Self {
            exit,
            code,
            message: message.into(),
        }
    }
}

pub(crate) fn usage(message: impl Into<String>) -> Failure {
    Failure::new(Exit::Usage, None, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::AFTER_HELP;

    const ALL: [Exit; 9] = [
        Exit::Success,
        Exit::Internal,
        Exit::Usage,
        Exit::ToolError,
        Exit::Rejected,
        Exit::Transient,
        Exit::Unreachable,
        Exit::Unsupported,
        Exit::Interrupted,
    ];

    #[test]
    fn exit_codes_are_a_stable_contract_documented_in_help() {
        let codes: Vec<u8> = ALL.into_iter().map(Exit::code).collect();
        assert_eq!(codes, [0, 1, 2, 3, 4, 5, 6, 7, 130]);
        for exit in ALL {
            let line = format!("{:>3}  ", exit.code());
            assert!(AFTER_HELP.contains(&line), "help documents exit {line}");
        }
    }
}
