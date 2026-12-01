fn main() {
    // Reserve stack address space for Go's supported 10,000 JSON nesting levels.
    // Pages are committed on demand, so ordinary helper commands stay lightweight.
    let result = std::thread::Builder::new()
        .name("platform-helper".into())
        .stack_size(64 << 20)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("helper runtime")
                .block_on(execute())
        });
    match result {
        Ok(worker) => std::process::exit(worker.join().unwrap_or(1)),
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }
}

async fn execute() -> i32 {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    match elysian_platform_helper::run(&arguments).await {
        Ok(output) => {
            print!("{output}");
            0
        }
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}
