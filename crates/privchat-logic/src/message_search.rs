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
    // 冗余 participant 不作旁路）；群成员和频道参与记录须同时有效。
    sql.push_str(
                " AND EXISTS (SELECT 1 FROM privchat_channels c \
                   WHERE c.channel_id = m.channel_id AND ( \
                     (c.channel_type = 0 AND (c.direct_user1_id = $3 OR c.direct_user2_id = $3)) \
                     OR (c.channel_type <> 0 AND EXISTS ( \
                         SELECT 1 FROM privchat_channel_participants p \
                         JOIN privchat_group_members gm ON gm.group_id=c.group_id \
                             AND gm.user_id=p.user_id AND gm.left_at IS NULL \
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

const SNIPPET_CONTEXT_CHARS: usize = 24;
/// ILIKE 模式转义：\ % _ 是 LIKE 元字符，query 里出现时按字面匹配。
pub fn escape_ilike(query: &str) -> String {
    let mut escaped = String::with_capacity(query.len() + 8);
    for ch in query.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    format!("%{}%", escaped)
}

/// 大小写不敏感的字符级 snippet + 命中区间（相对 snippet 的字符偏移，[start,end)）。
/// 按字符不按字节：客户端（Kotlin/TS/Swift）都以字符/码点处理高亮更稳。
pub fn build_snippet(content: &str, query: &str) -> (String, Vec<(u32, u32)>) {
    let lower1 = |c: char| c.to_lowercase().next().unwrap_or(c);
    let chars: Vec<char> = content.chars().collect();
    let lc: Vec<char> = chars.iter().map(|c| lower1(*c)).collect();
    let q: Vec<char> = query.chars().map(lower1).collect();
    let qlen = q.len();

    // 找第一处命中
    let mut first: Option<usize> = None;
    if qlen > 0 && lc.len() >= qlen {
        'outer: for i in 0..=(lc.len() - qlen) {
            for j in 0..qlen {
                if lc[i + j] != q[j] {
                    continue 'outer;
                }
            }
            first = Some(i);
            break;
        }
    }

    let (start, end) = match first {
        Some(i) => (
            i.saturating_sub(SNIPPET_CONTEXT_CHARS),
            (i + qlen + SNIPPET_CONTEXT_CHARS).min(chars.len()),
        ),
        // 理论上 ILIKE recheck 保证有命中；兜底取头部
        None => (0, chars.len().min(60)),
    };

    let prefix_ellipsis = start > 0;
    let suffix_ellipsis = end < chars.len();
    let offset = if prefix_ellipsis { 1u32 } else { 0 };

    let mut snippet = String::new();
    if prefix_ellipsis {
        snippet.push('…');
    }
    snippet.extend(&chars[start..end]);
    if suffix_ellipsis {
        snippet.push('…');
    }

    // 窗口内全部命中（相对 snippet 偏移），上限 8 段
    let mut ranges = Vec::new();
    if qlen > 0 && end - start >= qlen {
        let win = &lc[start..end];
        let mut i = 0;
        while i + qlen <= win.len() && ranges.len() < 8 {
            if win[i..i + qlen] == q[..] {
                ranges.push((i as u32 + offset, (i + qlen) as u32 + offset));
                i += qlen;
            } else {
                i += 1;
            }
        }
    }
    (snippet, ranges)
}

use anyhow::ensure;
#[cfg(feature = "directory-link")]
use bincode::Options;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, PartialEq)]
struct Request<'a> {
    viewer: u64,
    channel: Option<u64>,
    query: &'a str,
    cursor: Option<(i64, i64)>,
    limit: u8,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Hit {
    pub channel_id: i64,
    pub message_id: i64,
    pub sender_id: i64,
    pub created_at: i64,
    pub snippet: String,
    pub ranges: Vec<(u32, u32)>,
}

impl Request<'_> {
    fn validate(&self) -> anyhow::Result<()> {
        let valid = |id| (1..=i64::MAX as u64).contains(&id);
        ensure!(
            valid(self.viewer)
                && self.channel.is_none_or(valid)
                && (1..=50).contains(&self.limit)
                && self.cursor.is_none_or(|(ts, id)| ts > 0 && id > 0)
                && (2..=64).contains(&self.query.chars().count())
                && self.query.trim() == self.query
                && !self.query.contains('\0'),
            "invalid search request"
        );
        Ok(())
    }

    async fn load(&self, pool: &sqlx::PgPool) -> anyhow::Result<Vec<Hit>> {
        let rows = search_visible(
            pool,
            self.viewer,
            self.channel,
            SearchInput::Raw(self.query),
            &escape_ilike(self.query),
            self.cursor,
            self.limit.into(),
        )
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let (snippet, ranges) = build_snippet(&row.content, self.query);
                Hit {
                    channel_id: row.channel_id,
                    message_id: row.message_id,
                    sender_id: row.sender_id,
                    created_at: row.created_at,
                    snippet,
                    ranges,
                }
            })
            .collect())
    }

    #[cfg(feature = "directory-link")]
    fn decode(&self, bytes: &[u8]) -> anyhow::Result<Vec<Hit>> {
        ensure!(bytes.len() <= 65536, "oversized history reply");
        let (request, hits): (Request<'_>, Vec<Hit>) = codec().deserialize(bytes)?;
        ensure!(
            &request == self && hits.len() <= self.limit as usize,
            "mismatched history reply"
        );
        let mut previous = self.cursor;
        for hit in &hits {
            let key = (hit.created_at, hit.message_id);
            let n = hit.snippet.chars().count() as u32;
            ensure!(
                hit.channel_id > 0
                    && hit.message_id > 0
                    && hit.created_at > 0
                    && self.channel.is_none_or(|id| id == hit.channel_id as u64)
                    && previous.is_none_or(|p| key < p)
                    && n <= 114
                    && hit.ranges.len() <= 8
                    && hit.ranges.iter().all(|&(a, b)| a < b && b <= n)
                    && hit.ranges.windows(2).all(|w| w[0].1 <= w[1].0),
                "invalid history hit"
            );
            previous = Some(key);
        }
        Ok(hits)
    }
}

#[cfg(feature = "directory-link")]
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(65536)
        .reject_trailing_bytes()
}

#[cfg(feature = "directory-link")]
pub(crate) async fn serve(pool: &sqlx::PgPool, bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    let request: Request<'_> = codec().deserialize(bytes)?;
    request.validate()?;
    let hits = request.load(pool).await?;
    Ok(codec().serialize(&(request, hits))?)
}

impl crate::channel::entities::Reads<'_> {
    pub async fn history_search(
        &self,
        viewer: u64,
        channel: Option<u64>,
        query: &str,
        cursor: Option<(i64, i64)>,
        limit: u8,
    ) -> anyhow::Result<Vec<Hit>> {
        let request = Request {
            viewer,
            channel,
            query,
            cursor,
            limit,
        };
        request.validate()?;
        #[cfg(feature = "directory-link")]
        if let Some(remote) = self.remote() {
            let bytes = remote.history_search(&codec().serialize(&request)?).await?;
            return request.decode(&bytes);
        }
        request.load(self.pool()?).await
    }
}
