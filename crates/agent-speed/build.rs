fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // 默认清单：asInvoker（不提权）+ PerMonitorV2 DPI + UTF-8 + 长路径
        embed_manifest::embed_manifest(embed_manifest::new_manifest("AgentSpeedPlugin"))
            .expect("failed to embed Windows application manifest");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
