fn main() {
    // Debug/test builds keep element ids and type names so UI tests can query elements
    // (i-slint-backend-testing); release builds stay lean.
    //
    // Translations (docs/TRANSLATING.md): every lang/<code>/LC_MESSAGES/sdm-ui.po is compiled
    // into the binary; the language is picked at run time with slint::select_bundled_translation.
    // No default context: one msgid means the same everywhere, and the Rust side (src/i18n.rs)
    // reads the same catalogs without contexts.
    let config = slint_build::CompilerConfiguration::new()
        .with_debug_info(std::env::var("PROFILE").as_deref() == Ok("debug"))
        .with_bundled_translations("lang")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config).expect("compile ui");

    // The app icon in the exe, for Explorer, pinned shortcuts and "Open with".
    println!("cargo:rerun-if-changed=../../assets/sdm.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new().set_icon("../../assets/sdm.ico").compile().expect("exe icon");
    }
}
