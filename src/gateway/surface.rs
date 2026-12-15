use rmcp::model::ProtocolVersion;
use rmcp::service::{RequestContext, RoleServer};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Surface {
    Modern,
    Legacy,
}

impl Surface {
    pub(crate) fn of(context: &RequestContext<RoleServer>) -> Self {
        if context
            .protocol_version()
            .is_some_and(|version| version.as_str() >= ProtocolVersion::V_2026_07_28.as_str())
        {
            Self::Modern
        } else {
            Self::Legacy
        }
    }

    pub(crate) fn is_modern(self) -> bool {
        self == Self::Modern
    }
}
