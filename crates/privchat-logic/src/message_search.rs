/// search 命中投影（spec §4：只回 snippet 所需字段，不是完整消息——
/// 命中结果不允许回填本地 message 表，完整消息走 get/around）。
#[derive(Debug, sqlx::FromRow)]
pub struct MessageSearchHit {
    pub message_id: i64,
    pub channel_id: i64,
    pub sender_id: i64,
    pub message_type: i16,
    pub content: String,
    pub created_at: i64,
}

pub enum SearchInput<'a> {
    Raw(&'a str),
    Tokens(&'a str),
}

/// The uncorrelated subquery tokenizes once using the same function as the GIN index.
/// Both scopes recheck visibility in the snapshot that supplies the snippet.
pub async fn search_visible(
    pool: &sqlx::PgPool,
    user_id: u64,
    scope_channel: Option<u64>,
    input: SearchInput<'_>,
    ilike_pattern: &str,
    cursor: Option<(i64, i64)>,
    limit: i64,
) -> Result<Vec<MessageSearchHit>, sqlx::Error> {
    let mut sql = String::from(
        r#"
            SELECT message_id, channel_id, sender_id, message_type, content, created_at
            FROM privchat_messages m
            WHERE privchat_search_tokens(m.content) @@ to_tsquery('simple', (
                SELECT CASE WHEN $4 THEN
                    array_to_string(tsvector_to_array(privchat_search_tokens($1)), ' & ')
                ELSE $1 END
            ))
              AND m.content ILIKE $2 ESCAPE '\'
              -- 只搜文本消息：系统/媒体消息的 content 是结构化 JSON（模板引用、
              -- file_id 等），把它们放进全文命中就是把协议内部结构当聊天记录端
              -- 给用户看（生产实拍：搜 "Test" 命中一条 system.friend_request 的
              -- 原始 JSON）。
              AND m.message_type = 0
              AND m.revoked = false
              AND m.deleted = false
            "#,
    );
    // 两种范围的成员可见严格按 channel_type：Direct 只认 direct_user1/2（权威源，
    // 冗余 participant 不作旁路）；群/房间只认 participants(left_at IS NULL)。
    sql.push_str(
                " AND EXISTS (SELECT 1 FROM privchat_channels c \
                   WHERE c.channel_id = m.channel_id AND ( \
                     (c.channel_type = 0 AND (c.direct_user1_id = $3 OR c.direct_user2_id = $3)) \
                     OR (c.channel_type <> 0 AND EXISTS ( \
                         SELECT 1 FROM privchat_channel_participants p \
                         WHERE p.channel_id = m.channel_id AND p.user_id = $3 AND p.left_at IS NULL)) \
                   ))",
            );
    if scope_channel.is_some() {
        sql.push_str(" AND m.channel_id = $5");
    }
    if cursor.is_some() {
        sql.push_str(if scope_channel.is_some() {
            " AND (m.created_at, m.message_id) < ($6, $7)"
        } else {
            " AND (m.created_at, m.message_id) < ($5, $6)"
        });
    }
    // Four statement shapes per connection, independent of the requested page size.
    let limit_slot = 5 + usize::from(scope_channel.is_some()) + 2 * usize::from(cursor.is_some());
    sql.push_str(&format!(
        " ORDER BY m.created_at DESC, m.message_id DESC LIMIT ${limit_slot}"
    ));

    let (text, raw) = match input {
        SearchInput::Raw(v) => (v, true),
        SearchInput::Tokens(v) => (v, false),
    };
    let mut query = sqlx::query_as::<_, MessageSearchHit>(&sql)
        .bind(text)
        .bind(ilike_pattern)
        .bind(user_id as i64)
        .bind(raw);
    if let Some(cid) = scope_channel {
        query = query.bind(cid as i64);
    }
    if let Some((ts, id)) = cursor {
        query = query.bind(ts).bind(id);
    }

    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL statement_timeout = 4000")
        .execute(&mut *tx)
        .await?;
    let rows = query.bind(limit.clamp(1, 50)).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(rows)
}
