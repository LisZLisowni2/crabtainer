//! # Publish handler
//!
//! Converts a built layout into a reusable image in the image store: the
//! layout's `rootfs/` becomes `layer_0.tar.gz` and its OCI config is reduced
//! to the image fields (env, entrypoint, cmd) used by `FROM`.

use crate::engine::support::paths::CrabtainerPaths;
use oci_spec::image::{ConfigBuilder, ImageConfigurationBuilder};

/// Publishes the layout `tag` as an image stored under `name`.
///
/// Fails (with a message) when an image with that name already exists. The
/// rootfs is archived with the host `tar` command and moved next to the new
/// image's `config.json`; a failed move removes the partially created image
/// directory.
///
/// # Arguments
///
/// * `tag` - Tag of the layout in the layout store.
/// * `name` - Alias to store the generated image under.
pub async fn publish_layout(tag: String, name: String) {
    let store = CrabtainerPaths::layout_store_dir();
    let image_store = CrabtainerPaths::image_store_dir();
    let path = store.join(tag);
    let layer_save_path = path.join("layer_0.tar.gz");
    let layer_save_path_str = layer_save_path
        .to_str()
        .expect("[CRITICAL] Failed to convert PathBuf to &str");
    let image_path = image_store.join(name);
    let rootfs = path.join("rootfs");

    if tokio::fs::metadata(&image_path).await.is_ok() {
        eprintln!("[ERROR] Image with that name already exists");
        return;
    }

    if let Ok(cfg_str) = std::fs::read_to_string(path.join("config.json"))
        && let Ok(cfg) = serde_json::from_str::<oci_spec::image::Config>(&cfg_str)
        && let Some(root) = rootfs.to_str()
    {
        match tokio::process::Command::new("tar")
            .args(["-czf", layer_save_path_str, root])
            .status()
            .await
        {
            Ok(code) => {
                if !code.success() {
                    eprintln!("[ERROR] Failed `tar` command: {}", code);
                }
            }
            Err(e) => {
                eprintln!("[ERROR] Failed to execute `tar` command: {}", e)
            }
        }

        tokio::fs::create_dir_all(&image_path)
            .await
            .expect("[CRITICAL] Failed to create image store path");

        if tokio::fs::rename(layer_save_path, &image_path.join("layer_0.tar.gz"))
            .await
            .is_err()
        {
            tokio::fs::remove_dir_all(&image_path)
                .await
                .expect("[CRITICAL] Failed to delete broken image");
        } else {
            let cfg_env = cfg.env().clone().unwrap_or_default();

            let cfg_cmd = cfg.cmd().clone().unwrap_or_default();

            let cfg_entrypoint = cfg.entrypoint().clone().unwrap_or_default();

            let image_config = ImageConfigurationBuilder::default()
                .config(
                    ConfigBuilder::default()
                        .env(cfg_env)
                        .entrypoint(cfg_entrypoint)
                        .cmd(cfg_cmd)
                        .build()
                        .expect("[CRITICAL] Failed to create config"),
                )
                .build()
                .expect("[CRITICAL] Failed to create image spec");

            image_config
                .to_file_pretty(image_path.join("config.json"))
                .expect("[CRITICAL] Failed to write image spec");
        }
    } else {
        eprintln!("[CRITICAL] Failed to convert rootfs to &str or open config file");
    }
}
