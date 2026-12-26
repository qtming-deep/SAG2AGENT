//! 从领域类型生成 MCP 工具的 JSON Schema，保证契约文档与实现一致。
//!
//! 运行：`cargo run -p sag2agent-cli --example generate_schemas`

use std::path::Path;

use sag2agent_core::domain::retrieval::{
    QueryRequest, QueryResponse, ReadDocRequest, ReadDocResponse,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/contracts");
    std::fs::create_dir_all(&out)?;
    let schemas: [(&str, serde_json::Value); 4] = [
        (
            "query-request.schema.json",
            schemars::schema_for!(QueryRequest).into(),
        ),
        (
            "query-response.schema.json",
            schemars::schema_for!(QueryResponse).into(),
        ),
        (
            "read-doc-request.schema.json",
            schemars::schema_for!(ReadDocRequest).into(),
        ),
        (
            "read-doc-response.schema.json",
            schemars::schema_for!(ReadDocResponse).into(),
        ),
    ];
    for (name, schema) in schemas {
        let path = out.join(name);
        std::fs::write(
            &path,
            format!("{}\n", serde_json::to_string_pretty(&schema)?),
        )?;
        println!("wrote {}", path.display());
    }
    Ok(())
}
