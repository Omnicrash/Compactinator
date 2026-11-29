use embed_manifest::manifest::{DpiAwareness, ExecutionLevel};
use embed_manifest::{embed_manifest, new_manifest};

fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        embed_manifest(
            new_manifest("Compactinator")
                // The update test needs no admin rights.
                .requested_execution_level(if std::env::var_os("CARGO_FEATURE_UPDATE_TEST").is_some() {
                    ExecutionLevel::AsInvoker
                } else {
                    ExecutionLevel::RequireAdministrator
                })
                .dpi_awareness(DpiAwareness::PerMonitorV2),
        )
        .expect("embed manifest");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
