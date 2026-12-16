mod aggregate;
mod failure;
mod forward;
mod gateway;
mod handler;
mod legacy;
mod parked;
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "profile filtering is wired into the gateway by mcp-relay#4"
    )
)]
mod profile;
mod progressive;
mod response;
mod state;
mod surface;

pub(crate) use forward::{RelayMeta, forwarded_meta, mirrored, send_direct};
pub(crate) use gateway::Gateway;
pub(crate) use profile::Selection;
pub(crate) use surface::Surface;
