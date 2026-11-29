fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        // Export our `pipe2` interposer in the dynamic symbol table so Valve's
        // dlopen'd `linux64/steamclient.so` resolves to it when running under
        // FreeBSD Linuxulator (whose `linux_pipe2` rejects `O_DIRECT` with EINVAL).
        println!("cargo:rustc-link-arg=-Wl,--export-dynamic-symbol=pipe2");
    }
}
