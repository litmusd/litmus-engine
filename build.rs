fn main() {
    let schemas = [
        "proto/litmus/server/v1/server.proto",
        "proto/litmus/engine/v1/engine.proto",
    ];
    for schema in schemas {
        println!("cargo:rerun-if-changed={schema}");
    }
    prost_build::compile_protos(&schemas, &["proto"])
        .expect("compile local server and engine contracts (is protoc installed?)");
}
