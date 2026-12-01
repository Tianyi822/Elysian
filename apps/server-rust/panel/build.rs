use std::{env, fs, io, path::Path};

fn embed_directory(root: &Path, directory: &Path, source: &mut String) -> io::Result<()> {
    let mut entries = fs::read_dir(directory)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            embed_directory(root, &path, source)?;
        } else if file_type.is_file() {
            let key = path.strip_prefix(root).expect("child of Web dist");
            let key = key
                .to_str()
                .ok_or(io::ErrorKind::InvalidData)?
                .replace('\\', "/");
            let path = path.to_str().ok_or(io::ErrorKind::InvalidData)?;
            source.push_str(&format!("    ({key:?}, include_bytes!({path:?})),\n"));
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Web dist contains a non-regular entry",
            ));
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let out = env::var_os("OUT_DIR").expect("Cargo OUT_DIR");
    let out = Path::new(&out);
    embed_harness_schema(out)?;

    const VARIABLE: &str = "ELYSIAN_WEB_DIST";
    println!("cargo:rerun-if-env-changed={VARIABLE}");
    let mut source = String::from("&[\n");
    if let Some(path) = env::var_os(VARIABLE) {
        let root = fs::canonicalize(Path::new(&path))?;
        if !root.join("index.html").is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Web dist is missing index.html",
            ));
        }
        println!("cargo:rerun-if-changed={}", root.display());
        embed_directory(&root, &root, &mut source)?;
    }
    source.push_str("]\n");
    fs::write(out.join("assets.rs"), source)
}

fn embed_harness_schema(out: &Path) -> io::Result<()> {
    const INVENTORY: &str = "../compat/go-inventory.json";
    println!("cargo:rerun-if-changed={INVENTORY}");
    let baseline: serde_json::Value = serde_json::from_reader(fs::File::open(INVENTORY)?)?;
    let schema = &baseline["harnessSqlite"];
    assert_eq!(schema["version"], 12);
    let objects = schema["objects"]
        .as_array()
        .expect("Harness schema inventory");

    // Create tables before their indexes and triggers. SQLite builds implicit indexes itself.
    let mut sql = String::new();
    let mut objects_source = String::from("const REQUIRED_OBJECTS: &[(&str, &str)] = &[\n");
    for kind in ["table", "index", "view", "trigger"] {
        for object in objects.iter().filter(|object| object["type"] == kind) {
            let name = object["name"].as_str().expect("SQLite object name");
            objects_source.push_str(&format!("    ({kind:?}, {name:?}),\n"));
            if !name.starts_with("sqlite_")
                && let Some(statement) = object["sql"].as_str()
            {
                sql.push_str(statement);
                sql.push_str(";\n");
            }
        }
    }
    objects_source.push_str("];\n");
    fs::write(out.join("harness-schema.sql"), sql)?;
    fs::write(out.join("harness-schema.rs"), objects_source)
}
