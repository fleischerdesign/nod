//! `nod agent add|list|revoke|rotate`: CLI-only agent credential management.
//!
//! These commands talk to the local daemon control socket; they are not
//! catalog operations and are not exposed to MCP.

use colored::Colorize;

use crate::application::contract::ApiError;
use crate::commands::output::OutputOptions;
use crate::config::options::AgentCommands;
use crate::domain::agent::{AgentCredentialMetadata, IssuedAgentCredential};
use crate::domain::control::ResolvedDaemonTarget;
use crate::infrastructure::control::DaemonClient;

fn local_target(socket: &str) -> ResolvedDaemonTarget {
    ResolvedDaemonTarget::Local {
        socket: socket.to_string(),
    }
}

fn print_issued(issued: &IssuedAgentCredential) {
    println!("{} agent {}", "✓".green(), issued.credential.agent);
    println!("  id:         {}", issued.credential.id);
    if let Some(owner) = &issued.credential.owner_user {
        println!("  owner:      {owner}");
    }
    println!("  token:      {}", issued.token);
    println!(
        "  {}",
        "store this token now; it will not be shown again".yellow()
    );
}

fn print_metadata(credential: &AgentCredentialMetadata) {
    let state = if credential.revoked_at.is_some() {
        "revoked".red().to_string()
    } else {
        "active".green().to_string()
    };
    println!(
        "{} {} {} owner={} created={}",
        credential.id,
        credential.agent,
        state,
        credential.owner_user.as_deref().unwrap_or("-"),
        credential.created_at.to_rfc3339()
    );
}

/// Executes one `nod agent` subcommand.
pub async fn execute(command: AgentCommands, output: &OutputOptions) -> Result<(), ApiError> {
    let client = DaemonClient::from_env();
    match command {
        AgentCommands::Add {
            name,
            owner,
            socket,
        } => {
            let issued = client
                .agent_add(&local_target(&socket), &name, owner.as_deref())
                .await?;
            if output.is_machine() {
                output.emit_success(crate::application::catalog::cli_ops::AGENT_ADD, &issued)?;
            } else {
                print_issued(&issued);
            }
        }
        AgentCommands::List { socket } => {
            let agents = client.agent_list(&local_target(&socket)).await?;
            if output.is_machine() {
                output.emit_success(
                    crate::application::catalog::cli_ops::AGENT_LIST,
                    &serde_json::json!({ "agents": agents }),
                )?;
            } else if agents.is_empty() {
                println!("No agent credentials recorded.");
            } else {
                for credential in &agents {
                    print_metadata(credential);
                }
            }
        }
        AgentCommands::Revoke { name, socket } => {
            let revoked = client.agent_revoke(&local_target(&socket), &name).await?;
            if output.is_machine() {
                output
                    .emit_success(crate::application::catalog::cli_ops::AGENT_REVOKE, &revoked)?;
            } else {
                println!("{} Revoked agent {}", "✓".green(), revoked.agent);
            }
        }
        AgentCommands::Rotate { name, socket } => {
            let issued = client.agent_rotate(&local_target(&socket), &name).await?;
            if output.is_machine() {
                output.emit_success(crate::application::catalog::cli_ops::AGENT_ROTATE, &issued)?;
            } else {
                print_issued(&issued);
            }
        }
    }
    Ok(())
}
