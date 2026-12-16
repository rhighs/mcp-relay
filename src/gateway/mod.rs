mod aggregate;
mod failure;
mod forward;
mod gateway;
mod legacy;
mod parked;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "profile filtering is wired into routing by mcp-relay#3"
    )
)]
mod profile;
mod progressive;
mod response;
mod state;
mod surface;

pub(crate) use forward::{RelayMeta, forwarded_meta, mirrored, send_direct};
pub(crate) use gateway::Gateway;
pub(crate) use surface::Surface;
