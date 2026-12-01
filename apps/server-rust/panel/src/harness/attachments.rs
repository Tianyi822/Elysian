use super::{
    model::Problem,
    sessionstore::{SessionStore, UpdateError},
    state::{MessageAttachment, chat::validate_attachment_sizes, random_id, stamp},
};
use image::{ImageFormat, ImageReader};
use std::{io::Cursor, path::Path};
use tokio_util::sync::CancellationToken;

pub(crate) struct Upload {
    pub name: String,
    pub content: Vec<u8>,
}

pub(crate) fn upload(
    store: &dyn SessionStore,
    uploads: Vec<Upload>,
    cancel: &CancellationToken,
) -> Result<Vec<MessageAttachment>, Problem> {
    if uploads.is_empty() {
        return Err(Problem::new(400, "invalid-upload", "附件上传缺少文件"));
    }
    validate_attachment_sizes(uploads.iter().map(|file| file.content.len() as i64))?;
    let items = uploads
        .iter()
        .map(metadata)
        .collect::<Result<Vec<_>, _>>()?;
    let at = stamp().map_err(|_| unavailable())?;
    store
        .update(cancel, &mut |tx| {
            if store.write_faulted() {
                return Err(std::io::Error::other(unavailable()));
            }
            for (item, file) in items.iter().zip(&uploads) {
                tx.save_attachment(item, &at, &file.content)?;
            }
            Ok(())
        })
        .map_err(|err| match err {
            UpdateError::CommitUnknown(_) => Problem::new(
                503,
                "storage-commit-unconfirmed",
                "保存结果尚未确认，已暂停执行；请使用原请求标识核实，不能重复提交操作",
            ),
            UpdateError::NotCommitted(ref error)
                if error.kind() == std::io::ErrorKind::Interrupted =>
            {
                Problem::new(
                    408,
                    "request-cancelled",
                    "请求已取消或超时，可使用原请求标识查询结果",
                )
            }
            UpdateError::NotCommitted(_) => unavailable(),
        })?;
    Ok(items)
}

fn metadata(file: &Upload) -> Result<MessageAttachment, Problem> {
    let invalid_format = || {
        Problem::new(
            400,
            "invalid-attachment-format",
            "附件必须是 JPEG 或 PNG 图片",
        )
    };
    let (format, mime) = if file.content.starts_with(b"\xff\xd8\xff") {
        (ImageFormat::Jpeg, "image/jpeg")
    } else if file.content.starts_with(b"\x89PNG\r\n\x1a\n") {
        (ImageFormat::Png, "image/png")
    } else {
        return Err(invalid_format());
    };
    let (width, height) = ImageReader::with_format(Cursor::new(&file.content), format)
        .into_dimensions()
        .map_err(|_| invalid_format())?;
    if !(1..=6000).contains(&width) || !(1..=6000).contains(&height) {
        return Err(Problem::new(
            400,
            "invalid-attachment-size",
            "图片单边尺寸不能超过 6000 像素",
        ));
    }
    let name = Path::new(&file.name)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&file.name)
        .trim();
    let name = if name.is_empty() { "图片" } else { name };
    // Go truncates at a byte offset and emits a replacement character for each split byte.
    let name = name.as_bytes()[..name.len().min(200)].utf8_chunks().fold(
        String::new(),
        |mut name, chunk| {
            name.push_str(chunk.valid());
            for _ in chunk.invalid() {
                name.push('�');
            }
            name
        },
    );
    Ok(MessageAttachment {
        id: random_id().map_err(|_| unavailable())?,
        name,
        mime_type: mime.into(),
        bytes: file.content.len() as i64,
        width: width.into(),
        height: height.into(),
    })
}

fn unavailable() -> Problem {
    Problem::new(
        503,
        "storage-unavailable",
        "任务存储不可用，无法确认运行状态",
    )
}
