// Compiles the server's Mumble.proto (shared with the C++ server, including the RustPTT
// keepalive-probe Ping extensions) with protox, so no protoc binary is needed.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let proto_dir = "../../src";
    let proto = format!("{proto_dir}/Mumble.proto");
    println!("cargo:rerun-if-changed={proto}");
    let fds = protox::compile([&proto], [proto_dir])?;
    prost_build::Config::new().compile_fds(fds)?;
    Ok(())
}
