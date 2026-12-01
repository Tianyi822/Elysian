use crate::harness::{
    sessionstore::Attachment,
    state::{MessageAttachment, batch::reject},
};
use rusqlite::{Connection, OptionalExtension, params};
use std::io;

pub(super) fn read(db: &Connection, id: &str) -> io::Result<Option<Attachment>> {
    db.query_row(
        "SELECT mime_type,content FROM agent_attachments WHERE id=?",
        [id],
        |row| {
            Ok(Attachment {
                mime_type: row.get(0)?,
                content: row.get(1)?,
            })
        },
    )
    .optional()
    .map_err(io::Error::other)
}

pub(super) fn delete_unbound(db: &Connection, id: &str) -> io::Result<()> {
    let removed = db
        .execute(
            "DELETE FROM agent_attachments WHERE id=? AND session_id IS NULL",
            [id],
        )
        .map_err(io::Error::other)?;
    if removed != 0 {
        return Ok(());
    }
    let exists = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_attachments WHERE id=?)",
            [id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if exists {
        Err(reject(
            400,
            "attachment-in-use",
            "附件已随消息发送，不能单独删除",
        ))
    } else {
        Err(reject(400, "attachment-not-found", "附件不存在"))
    }
}

pub(super) fn insert(
    db: &Connection,
    image: &MessageAttachment,
    at: &str,
    content: &[u8],
) -> io::Result<()> {
    db.execute(
        "INSERT INTO agent_attachments(id,session_id,mime_type,bytes,width,height,name,created_at,content)
         VALUES(?1,NULL,?2,?3,?4,?5,?6,?7,?8)",
        params![image.id,image.mime_type,image.bytes,image.width,image.height,image.name,at,content],
    ).map_err(io::Error::other)?;
    Ok(())
}

pub(super) fn prune_unbound(db: &Connection, cutoff: &str) -> io::Result<()> {
    db.execute(
        "DELETE FROM agent_attachments WHERE session_id IS NULL AND julianday(created_at)<julianday(?)",
        [cutoff],
    ).map_err(io::Error::other)?;
    Ok(())
}
