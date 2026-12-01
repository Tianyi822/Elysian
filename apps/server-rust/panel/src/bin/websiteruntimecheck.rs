use elysian_panel::websites;
use time::OffsetDateTime;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    match websites::fetch(OffsetDateTime::now_utc().date()).await {
        Ok(catalog) => {
            let mut total = 0;
            for (name, count) in [
                ("java", catalog.java.len()),
                ("node", catalog.node.len()),
                ("go", catalog.go.len()),
                ("python", catalog.python.len()),
            ] {
                println!("{name}：{count} 个正式版本选项");
                total += count;
            }
            println!("已从官方发布记录与 Docker 官方镜像库自动核对 {total} 个选项");
        }
        Err(error) => {
            eprintln!("运行时目录诊断失败：{error}");
            std::process::exit(1);
        }
    }
}
