use clap::error::{ContextKind, ContextValue, ErrorKind};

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

fn context(err: &clap::Error, kind: ContextKind) -> Option<String> {
    match err.get(kind)? {
        ContextValue::String(val) => Some(val.clone()),
        ContextValue::Strings(vals) => Some(vals.join(", ")),
        _ => None,
    }
}

pub(crate) fn clap_message(err: &clap::Error) -> String {
    let arg = context(err, ContextKind::InvalidArg);
    let mut msg = match (err.kind(), arg) {
        (ErrorKind::UnknownArgument, Some(arg)) if arg.starts_with("--") => {
            format!("unknown flag {}", arg.split('=').next().unwrap_or_default())
        }
        (ErrorKind::UnknownArgument, _) => "unexpected argument".to_owned(),
        (ErrorKind::InvalidSubcommand, _) => "unknown op".to_owned(),
        (ErrorKind::MissingRequiredArgument, Some(arg)) => format!("missing required: {arg}"),
        (kind, Some(arg)) => format!("{kind}: {arg}"),
        (kind, None) => kind.to_string(),
    };
    if let Some(valid) = context(err, ContextKind::ValidValue) {
        msg.push_str(&format!("; expected one of: {valid}"));
    }
    let suggested = context(err, ContextKind::SuggestedArg)
        .or_else(|| context(err, ContextKind::SuggestedSubcommand));
    if let Some(suggested) = suggested {
        msg.push_str(&format!("; did you mean {suggested}?"));
    }
    msg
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
