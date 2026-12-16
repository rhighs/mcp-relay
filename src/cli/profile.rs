use std::path::Path;

use anyhow::{Result, bail};

use super::args::ProfileCommand;
use crate::config::Config;

pub(super) async fn run(home: &Path, command: ProfileCommand) -> Result<()> {
    let mut config = Config::load(home).await?;
    match command {
        ProfileCommand::Add { name, entries } => {
            if config.profiles.contains_key(&name) {
                bail!(
                    "profile {name} already exists; remove it first with mcp-relay profile rm {name}"
                );
            }
            config.profiles.insert(name.clone(), entries);
            config.save(home).await?;
            println!("Added profile {name}. Running relays reload automatically.");
        }
        ProfileCommand::Rm { name } => {
            if config.profiles.remove(&name).is_none() {
                bail!("unknown profile {name}; run mcp-relay profile list to see profiles");
            }
            config.save(home).await?;
            println!("Removed profile {name}. Running relays reload automatically.");
        }
        ProfileCommand::List => {
            for (name, entries) in &config.profiles {
                println!("{name:20} {}", entries.join(" "));
            }
        }
    }
    Ok(())
}
