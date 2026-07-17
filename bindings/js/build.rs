fn main() {
    // Sets platform-specific linker flags for N-API cdylibs — without this,
    // macOS fails to link with undefined _napi_* symbols.
    napi_build::setup();
}
