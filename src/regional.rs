//! Optional native regional consensus. Only the standalone Msg binary installs
//! an authority. The ordinary server and Gate do not link a Raft implementation.
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{Postgres, Transaction};
use std::sync::{Arc, OnceLock};
use tokio::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard};

#[async_trait::async_trait]
pub trait Authority: Send + Sync {
    async fn replicate(&self, data: Vec<u8>) -> Result<()>;
    async fn barrier(&self) -> Result<()>;
}

static ACTIVE: OnceLock<Arc<dyn Authority>> = OnceLock::new();
static ORDER: RwLock<()> = RwLock::const_new(());
static CHANNELS: [Mutex<()>; 1024] = [const { Mutex::const_new(()) }; 1024];
static CLAIMS: [Mutex<()>; 1024] = [const { Mutex::const_new(()) }; 1024];
pub fn install(a: Arc<dyn Authority>) -> Result<()> {
    ACTIVE
        .set(a)
        .map_err(|_| anyhow::anyhow!("authority already installed"))
}
pub fn enabled() -> bool {
    ACTIVE.get().is_some()
}
pub fn failure(e: impl std::fmt::Display) -> crate::error::ServerError {
    crate::error::ServerError::Database(format!("regional commit unavailable: {e}"))
}
pub async fn barrier() -> Result<()> {
    if let Some(a) = ACTIVE.get() {
        a.barrier().await?
    }
    Ok(())
}
pub(crate) async fn order() -> Result<Option<tokio::sync::RwLockWriteGuard<'static, ()>>> {
    if !enabled() {
        return Ok(None);
    }
    let guard = tokio::time::timeout(std::time::Duration::from_secs(6), ORDER.write()).await?;
    barrier().await?;
    Ok(Some(guard))
}

// Complex multi-row commands take the exclusive gate above. Independent
// messages share it, then lock a channel and a client namespace in that order.
// Hash collisions only reduce concurrency. Neither lock table grows with traffic.
type MessageGuards = (
    RwLockReadGuard<'static, ()>,
    MutexGuard<'static, ()>,
    Option<MutexGuard<'static, ()>>,
);
async fn message_order(r: &AtomicMessageCommitRequest) -> Result<MessageGuards> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let claim = r.dedup_key.clone().or_else(|| {
        r.client_registry_claim.as_ref().map(|c| {
            format!(
                "client:{}:{}:{}",
                r.message.sender_id,
                c.device_id,
                r.message.local_message_id.unwrap_or(0)
            )
        })
    });
    let guards = tokio::time::timeout(std::time::Duration::from_secs(6), async {
        let shared = ORDER.read().await;
        let channel = CHANNELS[r.message.channel_id as usize % CHANNELS.len()]
            .lock()
            .await;
        let namespace = if let Some(key) = claim {
            let mut h = DefaultHasher::new();
            key.hash(&mut h);
            Some(CLAIMS[h.finish() as usize % CLAIMS.len()].lock().await)
        } else {
            None
        };
        (shared, channel, namespace)
    })
    .await?;
    barrier().await?;
    Ok(guards)
}

#[derive(Serialize, Deserialize)]
pub enum Image {
    V1(Box<Event>),
    Mute {
        channel: i64,
        user: i64,
        until: Option<i64>,
        ts: i64,
    },
    Rejected,
}
#[derive(Serialize, Deserialize)]
pub struct Event {
    pub commit: Value,
    pub message: Option<Value>,
    pub registry: Option<Value>,
    pub dedup: Option<Value>,
    pub outbox: Value,
    pub recipients: Vec<i64>,
    pub files: Vec<Value>,
    pub revoke: Option<(i64, i64, i64)>,
    pub rename: Option<(String, Option<String>, i64)>,
}
impl Image {
    pub fn position(&self) -> Option<(i64, i64)> {
        match self {
            Self::V1(e) => Some((e.commit["channel_id"].as_i64()?, e.commit["pts"].as_i64()?)),
            _ => None,
        }
    }
    pub fn validate(&self) -> Result<()> {
        if let Self::V1(e) = self {
            let (ch, pts) = self.position().context("missing timeline identity")?;
            ensure!(
                ch > 0
                    && pts > 0
                    && e.commit["id"].as_i64().is_some_and(|n| n > 0)
                    && e.outbox["event_id"] == e.commit["id"]
                    && e.outbox["channel_id"] == ch
                    && e.outbox["pts"] == pts
                    && e.commit["sender_id"].as_i64().is_some()
                    && e.commit["sender_id"] == e.outbox["sender_id"]
                    && e.commit["created_at"].as_i64().is_some()
                    && e.commit["server_msg_id"].as_i64().is_some()
                    && e.commit["canonical_event"].is_string()
                    && (e.outbox["event_kind"] == 1) == e.message.is_some()
                    && (e.outbox["event_kind"] == 2) == e.revoke.is_some()
                    && !e.recipients.is_empty(),
                "invalid dispatch identity"
            );
            if let Some(m) = &e.message {
                ensure!(
                    m["channel_id"] == ch
                        && m["sender_id"] == e.commit["sender_id"]
                        && m["pts"] == pts
                        && m["message_id"] == e.commit["server_msg_id"],
                    "invalid message identity"
                );
            }
            if let Some(r) = &e.registry {
                ensure!(
                    r["device_id"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty() && s.chars().count() <= 128)
                        && r["decision"]
                            .as_str()
                            .is_some_and(|s| s.chars().count() <= 20)
                        && r["sender_id"] == e.commit["sender_id"]
                        && r["local_message_id"] == e.commit["local_message_id"]
                        && r["server_msg_id"] == e.commit["server_msg_id"]
                        && r["pts"] == pts
                        && r["channel_id"] == ch,
                    "invalid client claim"
                );
            }
        }
        Ok(())
    }
    pub(crate) async fn submit(&self) -> Result<()> {
        self.validate()?;
        ACTIVE
            .get()
            .context("no authority")?
            .replicate(serde_json::to_vec(self)?)
            .await
    }
    pub async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        self.validate()?;
        match self {
            Self::Rejected => Ok(()),
            Self::Mute {
                channel,
                user,
                until,
                ts,
            } => {
                let n=sqlx::query("UPDATE privchat_group_members SET mute_until=$3,updated_at=$4 WHERE group_id=$1 AND user_id=$2 AND left_at IS NULL")
                    .bind(channel).bind(user).bind(until).bind(ts).execute(&mut **tx).await?;
                ensure!(n.rows_affected() == 1, "mute target changed");
                Ok(())
            }
            Self::V1(e) => e.persist(tx).await,
        }
    }
}
impl Event {
    // The less common attachment, revoke and group-rename paths use the
    // original SQL validation in an uncommitted transaction. Freeze its rows
    // before releasing locks, including recipients, file references and IDs.
    pub(crate) async fn capture(
        tx: &mut Transaction<'_, Postgres>,
        id: i64,
        revoke: Option<(i64, i64, i64)>,
        rename: Option<(String, Option<String>, i64)>,
    ) -> Result<Image> {
        let (commit,message,registry,dedup,outbox,recipients,files):(Value,Option<Value>,Option<Value>,Option<Value>,Value,Vec<i64>,Value)=
            sqlx::query_as("SELECT to_jsonb(c),
            (SELECT to_jsonb(m) FROM privchat_messages m WHERE m.message_id=c.server_msg_id AND m.pts=c.pts),
            (SELECT to_jsonb(r) FROM privchat_client_msg_registry r WHERE r.server_msg_id=c.server_msg_id),
            (SELECT to_jsonb(d) FROM privchat_message_dedup d WHERE d.message_id=c.server_msg_id),
            to_jsonb(o), ARRAY(SELECT user_id FROM privchat_message_dispatch_recipient WHERE event_id=c.id ORDER BY user_id),
            COALESCE((SELECT jsonb_agg(to_jsonb(f)) FROM privchat_message_file_refs f WHERE f.message_id=c.server_msg_id),'[]')
            FROM privchat_commit_log c JOIN privchat_message_dispatch_outbox o ON o.event_id=c.id WHERE c.id=$1")
            .bind(id).fetch_one(&mut **tx).await?;
        Ok(Image::V1(Box::new(Self {
            commit,
            message,
            registry,
            dedup,
            outbox,
            recipients,
            files: serde_json::from_value(files)?,
            revoke,
            rename,
        })))
    }
    async fn persist(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        let c = &self.commit;
        let ch = c["channel_id"].as_i64().unwrap();
        let pts = c["pts"].as_i64().unwrap();
        let id = c["id"].as_i64().unwrap();
        let ts = c["created_at"].as_i64().context("missing commit time")?;
        let n=sqlx::query("INSERT INTO privchat_channel_pts(channel_id,current_pts,created_at,updated_at)
            SELECT $1::bigint,$2::bigint,$3::bigint,$3 WHERE $2=1 OR EXISTS(SELECT FROM privchat_channel_pts WHERE channel_id=$1)
            ON CONFLICT(channel_id) DO UPDATE SET current_pts=excluded.current_pts,updated_at=excluded.updated_at
            WHERE privchat_channel_pts.current_pts=excluded.current_pts-1")
           .bind(ch).bind(pts).bind(ts).execute(&mut **tx).await?;
        ensure!(n.rows_affected() == 1, "unexpected previous channel PTS");
        if let Some((name, description, at)) = &self.rename {
            let changed = sqlx::query(
                "UPDATE privchat_groups SET name=$2,description=$3,updated_at=$4 WHERE group_id=$1",
            )
            .bind(ch)
            .bind(name)
            .bind(description)
            .bind(at)
            .execute(&mut **tx)
            .await?;
            ensure!(changed.rows_affected() == 1, "missing group profile");
        }
        macro_rules! insert {
            ($table:literal,$value:expr) => {
                sqlx::query(concat!(
                    "INSERT INTO ",
                    $table,
                    " SELECT * FROM jsonb_populate_record(NULL::",
                    $table,
                    ",$1)"
                ))
                .bind($value)
                .execute(&mut **tx)
                .await?
            };
        }
        if let Some(m) = &self.message {
            insert!("privchat_messages", m);
            if m["message_type"] != privchat_protocol::ContentMessageType::System.as_u32() {
                sqlx::query("INSERT INTO privchat_user_channels(user_id,channel_id,unread_count,is_pinned,is_muted,updated_at)
                    SELECT u,$2,1,false,false,$3 FROM unnest($1::bigint[]) u WHERE u<>$4 ORDER BY u
                    ON CONFLICT(user_id,channel_id) DO UPDATE SET unread_count=COALESCE(privchat_user_channels.unread_count,0)+1,
                    updated_at=excluded.updated_at")
                    .bind(&self.recipients).bind(ch).bind(ts).bind(m["sender_id"].as_i64().context("sender")?)
                    .execute(&mut **tx).await?;
            }
            let mid = m["message_id"].as_i64().context("missing message id")?;
            for f in &self.files {
                let changed=sqlx::query("UPDATE privchat_file_uploads SET business_type='message',business_id=$1
                    WHERE file_id=$2 AND uploader_id=$3 AND (business_type IS NULL OR business_type=''
                    OR business_id IS NULL OR business_id='' OR (business_type='message' AND business_id=$1))")
                    .bind(mid.to_string()).bind(f["file_id"].as_i64().context("missing file")?)
                    .bind(m["sender_id"].as_i64().context("sender")?).execute(&mut **tx).await?;
                ensure!(changed.rows_affected() == 1, "attachment ownership changed");
                insert!("privchat_message_file_refs", f);
            }
            sqlx::query(crate::repository::message_repo::ADVANCE_CHANNEL_MESSAGE_HEAD_SQL)
                .bind(ch)
                .bind(pts)
                .bind(mid)
                .execute(&mut **tx)
                .await?;
        }
        if let Some((target, at, by)) = self.revoke {
            let n=sqlx::query("UPDATE privchat_messages SET revoked=true,revoked_at=$1,revoked_by=$2,updated_at=$1 WHERE message_id=$3 AND channel_id=$4")
                .bind(at).bind(by).bind(target).bind(ch).execute(&mut **tx).await?;
            ensure!(n.rows_affected() == 1, "revoke target missing");
            sqlx::query("UPDATE privchat_user_channels uc SET unread_count=GREATEST(0,uc.unread_count-1),updated_at=$3
                FROM privchat_messages m WHERE m.message_id=$1 AND m.channel_id=$2 AND uc.channel_id=m.channel_id
                AND uc.user_id<>m.sender_id AND uc.unread_count>0 AND m.message_type<>$4
                AND COALESCE((SELECT last_read_pts FROM privchat_channel_read_cursor rc
                WHERE rc.user_id=uc.user_id AND rc.channel_id=uc.channel_id),0)<m.pts")
                .bind(target).bind(ch).bind(at).bind(privchat_protocol::ContentMessageType::System.as_u32() as i16)
                .execute(&mut **tx).await?;
        }
        insert!("privchat_commit_log", c);
        if let Some(r) = &self.registry {
            insert!("privchat_client_msg_registry", r);
        }
        if let Some(d) = &self.dedup {
            insert!("privchat_message_dedup", d);
        }
        insert!("privchat_message_dispatch_outbox", &self.outbox);
        sqlx::query("INSERT INTO privchat_message_dispatch_recipient(event_id,user_id,next_attempt_at) SELECT $1,u,$3 FROM unnest($2::bigint[]) u")
            .bind(id).bind(&self.recipients).bind(ts).execute(&mut **tx).await?;
        Ok(())
    }
}

use crate::repository::message_repo::{
    AtomicMessageCommitRequest, AtomicMessageCommitResult, PgMessageRepository,
};
use privchat_protocol::{
    CanonicalTimelineEvent, FlatBufferMessage, CANONICAL_TIMELINE_EVENT_SCHEMA_V1,
};
use serde_json::json;

impl PgMessageRepository {
    // Caller holds ORDER through the apply receipt. No business INSERT/UPDATE
    // on the proposal path. Sequence allocation may leave unused event IDs.
    pub(crate) async fn propose_message(
        &self,
        r: AtomicMessageCommitRequest,
    ) -> crate::error::Result<AtomicMessageCommitResult> {
        let _guards = message_order(&r).await.map_err(failure)?;
        let mut m = r.message;
        let local = m.local_message_id.unwrap_or_default();
        let duplicate = match (&r.dedup_key, &r.client_registry_claim) {
            (Some(_), Some(_)) => return Err(failure("conflicting claims")),
            (Some(key), None) => self.find_message_by_dedup_key(key).await?,
            (None, Some(claim)) if local != 0 => {
                self.find_message_by_client_registry(m.sender_id, &claim.device_id, local)
                    .await?
            }
            _ => None,
        };
        if let Some(message) = duplicate {
            if message.channel_id != m.channel_id || message.sender_id != m.sender_id {
                return Err(crate::error::ServerError::Validation(
                    "client claim belongs to another timeline".into(),
                ));
            }
            return Ok(AtomicMessageCommitResult {
                message,
                inserted: false,
                event_id: None,
                event_schema_version: None,
                canonical_event: None,
            });
        }
        if !matches!(&r.event,CanonicalTimelineEvent::NewMessage(e) if e.message_type==m.message_type)
        {
            return Err(failure("canonical type mismatch"));
        }
        let (kind, payload) = r
            .event
            .to_legacy_commit(m.channel_id, r.channel_type as u8)
            .map_err(failure)?;
        let canonical = r.event.encode_fb().map_err(failure)?;
        let mut tx = self.pool().begin().await.map_err(failure)?;
        let ch = m.channel_id as i64;
        let (ty,version,a,b):(i16,i64,Option<i64>,Option<i64>)=sqlx::query_as(
            "SELECT channel_type,membership_version,direct_user1_id,direct_user2_id FROM privchat_channels WHERE channel_id=$1 FOR UPDATE")
            .bind(ch).fetch_one(&mut *tx).await.map_err(failure)?;
        if crate::model::channel::ChannelType::from_wire_u8(r.channel_type as u8)
            .map(|t| t.to_i16())
            != Some(ty)
        {
            return Err(failure("channel type mismatch"));
        }
        let now = chrono::Utc::now().timestamp_millis();
        let mut recipients:Vec<i64>=match ty {
            0=>[a,b].into_iter().flatten().collect(),
            1=>sqlx::query_scalar("SELECT user_id FROM privchat_group_members WHERE group_id=$1 AND left_at IS NULL ORDER BY user_id FOR SHARE")
                .bind(ch).fetch_all(&mut *tx).await.map_err(failure)?,
            _=>sqlx::query_scalar("SELECT user_id FROM privchat_channel_participants WHERE channel_id=$1 AND left_at IS NULL ORDER BY user_id FOR SHARE")
                .bind(ch).fetch_all(&mut *tx).await.map_err(failure)?,
        };
        recipients.dedup();
        if !crate::config::is_system_user(m.sender_id) {
            let sender = m.sender_id as i64;
            if !recipients.contains(&sender) || (ty==1 && !sqlx::query_scalar::<_,bool>(
                "SELECT g.status=0 AND COALESCE(m.mute_until,0)<=$3 AND (NOT g.all_muted OR m.role IN (0,1))
                FROM privchat_groups g JOIN privchat_group_members m ON m.group_id=g.group_id
                WHERE g.group_id=$1 AND m.user_id=$2 AND m.left_at IS NULL FOR SHARE OF g")
                .bind(ch).bind(sender).bind(now).fetch_one(&mut *tx).await.map_err(failure)?){
                Image::Rejected.submit().await.map_err(failure)?;
                return Err(crate::error::ServerError::Validation("sender not allowed".into()))
            }
        }
        let (pts,id):(i64,i64)=sqlx::query_as("SELECT COALESCE((SELECT current_pts FROM privchat_channel_pts WHERE channel_id=$1),0)+1,nextval('privchat_commit_log_id_seq')")
            .bind(ch).fetch_one(&mut *tx).await.map_err(failure)?;
        m.pts = Some(pts);
        let (
            mid,
            _,
            sender,
            _,
            local_id,
            content,
            message_type,
            metadata,
            reply,
            created,
            updated,
            deleted,
            deleted_at,
            revoked,
            revoked_at,
            revoked_by,
        ) = m.to_db_values();
        let schema = CANONICAL_TIMELINE_EVENT_SCHEMA_V1;
        let message = json!({"message_id":mid,"channel_id":ch,"sender_id":sender,"pts":pts,"local_message_id":local_id,
            "message_type":message_type,"content":content,"metadata":metadata,"reply_to_message_id":reply,
            "created_at":created,"updated_at":updated,"deleted":deleted,"deleted_at":deleted_at,"revoked":revoked,
            "revoked_at":revoked_at,"revoked_by":revoked_by,"read_detail_expires_at":m.read_detail_expires_at_for_insert()});
        let commit = json!({"id":id,"pts":pts,"server_msg_id":mid,"local_message_id":local_id,"channel_id":ch,
            "channel_type":r.channel_type,"message_type":kind,"content":payload,"server_timestamp":created,
            "sender_id":sender,"sender_username":r.sender_username,"created_at":now,"event_schema_version":schema,
            "canonical_event":format!("\\x{}",hex::encode(&canonical))});
        let registry=r.client_registry_claim.filter(|_|local!=0).map(|claim|json!({"local_message_id":local_id,
            "server_msg_id":mid,"pts":pts,"channel_id":ch,"channel_type":r.channel_type,"sender_id":sender,
            "device_id":claim.device_id,"decision":claim.decision,"created_at":now}));
        let dedup = r
            .dedup_key
            .map(|key| json!({"dedup_key":key,"message_id":mid,"created_at":now}));
        let outbox = json!({"event_id":id,"channel_id":ch,"channel_type":ty,"pts":pts,"sender_id":sender,
            "event_kind":1,"membership_version":version,"status":0,"created_at":now});
        Image::V1(Box::new(Event {
            commit,
            message: Some(message),
            registry,
            dedup,
            outbox,
            recipients,
            files: vec![],
            revoke: None,
            rename: None,
        }))
        .submit()
        .await
        .map_err(failure)?;
        drop(tx);
        Ok(AtomicMessageCommitResult {
            message: m,
            inserted: true,
            event_id: Some(id as u64),
            event_schema_version: Some(schema),
            canonical_event: Some(canonical),
        })
    }
}
