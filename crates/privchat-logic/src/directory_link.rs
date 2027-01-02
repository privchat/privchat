//! Isolated msgtrans control listener. Only the operator's certificate map
//! can supply a role, node identity, capabilities and advertised endpoint.
use crate::directory::{Directory, Principal};
use anyhow::{ensure, Context, Result};
use msgtrans::{
    CloseReason, ConnectionInfo, Packet, Responder, SessionHandler, SessionId, SessionSender,
    TcpServerConfig, TransportServer, TransportServerBuilder,
};
use privchat_internal::directory_link::{Answer, Call, Request, DEADLINE, HEADER};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use tokio::sync::Semaphore;

pub struct PublicationService {
    writer: Option<sqlx::PgPool>,
    pool: sqlx::PgPool,
    permits: Semaphore,
}
impl PublicationService {
    pub async fn connect(url: &str) -> Result<Self> {
        let pool = primary::connect(url, primary::Access::Read, 4).await?;
        sqlx::query("SELECT u.file_id,u.uploader_id,o.plaintext_size,o.plaintext_sha256 FROM public.privchat_file_uploads u JOIN public.privchat_attachment_objects o USING(object_id) LIMIT 0").execute(&pool).await?;
        Ok(Self {
            writer: None,
            pool,
            permits: Semaphore::new(4),
        })
    }
    pub async fn with_writer(mut self, url: &str) -> Result<Self> {
        let pool = primary::connect(url, primary::Access::Write, 4).await?;
        let ok:bool=sqlx::query_scalar("SELECT NOT pg_is_in_recovery() AND current_setting('transaction_read_only')='off' AND to_regclass('public.privchat_file_publication_grants') IS NOT NULL").fetch_one(&pool).await?;
        ensure!(ok, "publication requires a migrated writable primary");
        sqlx::query("SELECT g.callback_sha256,u.callback_sha256
            FROM public.privchat_file_publication_grants g
            JOIN public.privchat_file_uploads u USING (file_id) LIMIT 0")
            .execute(&pool).await?;
        self.writer = Some(pool);
        Ok(self)
    }
    async fn download(&self, d: &Directory, who: &Principal, wire: &[u8]) -> Result<Vec<u8>> {
        use privchat_internal::directory_link::download::{Lookup, reply};
        let _permit = self.permits.try_acquire()?;
        let pool = self.writer.as_ref().ok_or_else(|| anyhow::anyhow!("download disabled"))?;
        let (token, q) = Lookup::decode(wire)?;
        d.require_issuer(who, token).await?;
        reply(q.user, crate::file_access::lookup(pool, q.user, q.file).await?)
    }
    async fn claim(&self, d: &Directory, who: &Principal, wire: &[u8]) -> Result<Vec<u8>> {
        use privchat_internal::directory_link::claim::{reply, Claim};
        let _permit = self.permits.try_acquire()?;
        let pool = self
            .writer
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("claims disabled"))?;
        let (token, request) = Claim::decode(wire)?;
        d.require_issuer(who, token).await?;
        let repo = crate::file_upload::FileUploadRepository::new(Arc::new(pool.clone()));
        reply(repo.claim(&request).await?.as_ref())
    }
    async fn issue(&self, d: &Directory, who: &Principal, wire: &[u8]) -> Result<Vec<u8>> {
        use privchat_internal::directory_link::issuance::{decode, Command};
        let _permit = self.permits.try_acquire()?;
        let pool = self
            .writer
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("issuance disabled"))?;
        let (token, request) = decode(wire)?;
        d.require_issuer(who, token).await?;
        let value: i64 = match request {
            Command::Exists(hash) => {
                i64::from(crate::file_upload::object_exists(pool, hash).await?)
            }
            Command::Allocate => {
                sqlx::query_scalar("SELECT nextval('public.privchat_file_uploads_id_seq')")
                    .fetch_one(pool)
                    .await?
            }
            Command::Callback { user, file, digest } => {
                i64::from(crate::file_upload::matches_callback(pool, user, file, &digest).await?)
            }
            Command::Grant {
                callback,
                node,
                generation,
                expiry,
                reservation,
            } => {
                d.require_private_target(token, node, generation).await?;
                crate::file_grant::issue(pool, d.cluster(), node, &reservation, expiry, callback).await?;
                reservation.input.reserved_file_id as i64
            }
        };
        Ok(value.to_be_bytes().to_vec())
    }
    async fn publish(&self, d: &Directory, who: &Principal, wire: &[u8]) -> Result<Vec<u8>> {
        let _permit = self.permits.try_acquire()?;
        let pool = self
            .writer
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("publication disabled"))?;
        let (token, q, commit) = privchat_internal::directory_link::publish::decode(wire)?;
        d.require_live_owner(who, token).await?;

        match crate::file_grant::resolve(pool, d.cluster(), &who.node, q, commit).await? {
            Some(result) => Ok(result.encode()?.to_vec()),
            None => Ok(vec![2]),
        }
    }
    async fn retire_s3(&self, d: &Directory, who: &Principal, wire: &[u8]) -> Result<Vec<u8>> {
        let _permit = self.permits.try_acquire()?;
        let pool = self.writer.as_ref().ok_or_else(|| anyhow::anyhow!("publication disabled"))?;
        let (token, query, expires) = privchat_internal::directory_link::publish::decode_retirement(wire)?;
        d.require_live_owner(who, token).await?;
        let keep = crate::file_grant::referenced_after_expiry(pool, d.cluster(), &who.node, query, expires).await?;
        d.require_live_owner(who, token).await?;
        Ok(vec![if keep { 1 } else { 2 }])
    }
    async fn check(&self, d: &Directory, who: &Principal, wire: &[u8]) -> Result<bool> {
        let _permit = self.permits.try_acquire()?;
        let (token, q) = privchat_internal::directory_link::Publication::decode(wire)?;
        d.require_live_file(who, token).await?;
        let row:Option<bool>=sqlx::query_scalar("SELECT u.uploader_id=$2 AND o.plaintext_size=$3 AND o.plaintext_sha256=$4
            FROM public.privchat_file_uploads u LEFT JOIN public.privchat_attachment_objects o USING(object_id)
            WHERE u.file_id=$1")
            .bind(q.file_id as i64).bind(q.uploader as i64).bind(q.size as i64).bind(hex::encode(q.sha256))
            .fetch_optional(&self.pool).await?;
        ensure!(row != Some(false), "publication identity mismatch");
        Ok(row.is_some())
    }
}

mod admission;
pub(crate) mod primary;

impl Directory {
    /// The standalone Logic listener owns this pool for its entire lifetime.
    pub async fn connect(url: &str, cluster: String) -> Result<Self> {
        let pool = primary::connect(url, primary::Access::Write, 8).await?;
        Self::open(pool, cluster).await
    }
}

mod login_writer;
pub use login_writer::mark_login_writer;

/// Called before either Logic listener accepts requests. A separate directory
/// database is supported unless login writes need its lease in the same transaction.
pub async fn verify_application_pools(
    directory: &Directory,
    moderation: Option<&ModerationService>,
    publication: Option<&PublicationService>,
    projection: Option<&crate::remote_projection::Service>,
) -> Result<()> {
    let mut pools = Vec::new();
    if let Some(service) = moderation {
        pools.push(("moderation", &service.pool));
        for (role, pool) in [
            ("planner", service.planner.as_ref()),
            ("call sweep", service.sweep.as_ref()),
            ("call mutations", service.mutations.as_ref().map(|(pool, _)| pool)),
            ("message commits", service.commits.as_ref()),
            ("call effects", service.effects.as_ref()),
            ("RTC settings", service.rtc.as_ref()),
            ("call peer", service.peer.as_ref()),
            ("call invites", service.invites.as_ref()),
            ("history", service.history.as_ref()),
            ("admin reads", service.admin_reads.as_ref()),
            ("message counts", service.stats.as_ref()),
            ("standalone channels", service.channels.as_ref()),
            ("login writer", service.login_writer.as_ref()),
        ] {
            if let Some(pool) = pool {
                pools.push((role, pool));
            }
        }
        if service.catalog.is_some() || service.login_writer.is_some() || service.channels.is_some() || service.sweep.is_some() || service.invites.is_some() || service.mutations.is_some() || service.peer.is_some() || service.rtc.is_some() || service.effects.is_some() {
            pools.push(("directory", directory.database()));
        }
    }
    if let Some(service) = publication {
        pools.push(("publication", &service.pool));
        if let Some(writer) = &service.writer {
            pools.push(("publication writer", writer));
        }
    }
    if let Some(service) = projection {
        pools.push(("projection", service.database()));
    }
    primary::verify(&pools).await
}

mod catalog;
pub struct ModerationService {
    catalog: Option<crate::catalog_rpc::CatalogEndpoint>,
    call_provider: Option<std::sync::Arc<dyn crate::call_push::CallPushProvider>>,
    call_permit: tokio::sync::Semaphore,
    sweep: Option<sqlx::PgPool>,
    commits: Option<sqlx::PgPool>,
    effects: Option<sqlx::PgPool>,
    rtc: Option<sqlx::PgPool>,
    peer: Option<sqlx::PgPool>,
    mutations: Option<(sqlx::PgPool, crate::call_store::config::CallConfig)>,
    invites: Option<sqlx::PgPool>,
    retention_permit: tokio::sync::Semaphore,
    sweep_permit: tokio::sync::Semaphore,
    channels: Option<sqlx::PgPool>,
    login_writer: Option<sqlx::PgPool>,
    admin_reads: Option<sqlx::PgPool>,
    stats: Option<sqlx::PgPool>,
    history: Option<sqlx::PgPool>,
    planner: Option<sqlx::PgPool>,
    pool: sqlx::PgPool,
    admission: admission::Admission,
}
impl ModerationService {
    pub async fn connect(url: &str) -> Result<Self> {
        let pool = primary::connect(url, primary::Access::Read, 8).await?;
        for sql in [
            "SELECT group_id,user_id,role,left_at,mute_until FROM privchat_group_members LIMIT 0",
            "SELECT sender_id,device_id,local_message_id FROM privchat_client_msg_registry LIMIT 0",
            "SELECT dedup_key FROM privchat_message_dedup LIMIT 0",
        ] {
            sqlx::query(sql).execute(&pool).await?;
        }
        Ok(Self {
            catalog: None,
            call_provider: None,
            sweep: None,
            commits: None,
            effects: None,
            rtc: None,
            peer: None,
            mutations: None,
            invites: None,
            retention_permit: tokio::sync::Semaphore::new(1),
            sweep_permit: tokio::sync::Semaphore::new(1),
            call_permit: tokio::sync::Semaphore::new(1),
            channels: None,
            login_writer: None,
            admin_reads: None,
            stats: None,
            history: None,
            planner: None,
            pool,
            admission: admission::Admission::new(),
        })
    }
    pub async fn with_message_commits(mut self, url: &str) -> Result<Self> {
        ensure!(self.channels.is_some(), "message commits require standalone channels");
        let pool = primary::connect(url, primary::Access::Write, 8).await?;
        let ready: bool = sqlx::query_scalar(
            "SELECT (SELECT bool_and(has_table_privilege('privchat_message_reactions',perm))
                FROM unnest(ARRAY['SELECT','INSERT','UPDATE','DELETE']) AS perm)
             AND has_column_privilege('privchat_users','privacy_settings','SELECT')
             AND has_column_privilege('privchat_users','privacy_settings','UPDATE')
             AND has_column_privilege('privchat_platform_settings','key','SELECT')
             AND has_column_privilege('privchat_platform_settings','value','SELECT')
             AND has_column_privilege('privchat_platform_settings','updated_at','SELECT')
             AND has_table_privilege('privchat_platform_settings','INSERT')
             AND has_column_privilege('privchat_platform_settings','value','UPDATE')
             AND has_column_privilege('privchat_platform_settings','updated_at','UPDATE')
             AND has_column_privilege('privchat_users','display_name','UPDATE')
             AND has_column_privilege('privchat_users','avatar_url','UPDATE')
             AND has_column_privilege('privchat_users','sync_version','SELECT')
             AND has_table_privilege('privchat_bot_follow','SELECT')
             AND has_table_privilege('privchat_bot_follow','INSERT')
             AND has_column_privilege('privchat_bot_follow','status','UPDATE')
             AND has_sequence_privilege('privchat_bot_follow_id_seq','USAGE')
             AND has_table_privilege('privchat_messages','INSERT')
             AND has_table_privilege('privchat_message_dedup','DELETE')
             AND has_any_column_privilege('privchat_message_dedup','UPDATE')
             AND has_table_privilege('privchat_commit_log','INSERT')
             AND has_table_privilege('privchat_client_msg_registry','INSERT')
             AND has_table_privilege('privchat_message_dispatch_outbox','INSERT')
             AND has_table_privilege('privchat_message_delivery_receipts','SELECT')
             AND has_table_privilege('privchat_message_delivery_receipts','INSERT')
             AND (SELECT bool_and(has_column_privilege('privchat_message_delivery_receipts',col,'UPDATE'))
                  FROM unnest(ARRAY['notify_batch','notify_owner','notify_due','notify_attempts','notify_sent']) AS col)
             AND has_table_privilege('privchat_message_dispatch_recipient','INSERT')
             AND has_table_privilege('privchat_channel_pts','UPDATE')
             AND has_column_privilege('privchat_users','qr_key','UPDATE')
             AND has_column_privilege('privchat_users','qr_key','SELECT')
             AND has_column_privilege('privchat_group_join_requests','handler_id','UPDATE')
             AND has_column_privilege('privchat_group_join_requests','reject_reason','UPDATE')
             AND has_column_privilege('privchat_groups','name','UPDATE')
             AND has_column_privilege('privchat_groups','description','UPDATE')
             AND has_column_privilege('privchat_groups','qr_key','UPDATE')
             AND has_column_privilege('privchat_group_join_requests','request_id','INSERT')
             AND has_column_privilege('privchat_group_join_requests','status','UPDATE')
             AND has_table_privilege('privchat_group_join_requests','SELECT')
             AND has_column_privilege('privchat_groups','member_count','UPDATE')
             AND has_column_privilege('privchat_group_members','joined_at','INSERT')
             AND has_column_privilege('privchat_group_members','left_at','UPDATE')
             AND has_column_privilege('privchat_channels','membership_version','UPDATE')
             AND has_column_privilege('privchat_channel_participants','joined_at','INSERT')
             AND has_column_privilege('privchat_user_channels','user_id','INSERT')
             AND has_column_privilege('privchat_message_dispatch_recipient','user_id','SELECT')
             AND (SELECT bool_and(has_column_privilege('privchat_user_channels',col,'SELECT')
                                AND has_column_privilege('privchat_user_channels',col,'UPDATE'))
                  FROM unnest(ARRAY['unread_count','updated_at']) AS columns(col))
             AND has_column_privilege('privchat_channel_membership_interval','joined_pts','INSERT')
             AND has_sequence_privilege('privchat_user_entity_sync_version_seq','USAGE')
             AND has_sequence_privilege('privchat_group_sync_version_seq','USAGE')
             AND has_sequence_privilege('privchat_group_member_sync_version_seq','USAGE')
             AND has_sequence_privilege('privchat_channel_membership_interval_id_seq','USAGE')",
        ).fetch_one(&pool).await?;
        ensure!(ready, "missing message commit privileges");
        // Check the standalone receipt read set before accepting traffic.
        for query in [
            "SELECT sender_id,device_id,local_message_id,server_msg_id,pts,channel_id,channel_type,decision,created_at FROM privchat_client_msg_registry LIMIT 0",
            "SELECT channel_id,pts,server_msg_id,sender_id,server_timestamp FROM privchat_commit_log LIMIT 0",
            "SELECT channel_id,pts,message_id,sender_id,created_at,local_message_id FROM privchat_messages LIMIT 0",
            "SELECT message_id,dedup_key FROM privchat_message_dedup LIMIT 0",
            "SELECT session_state,session_version,user_id,device_id FROM privchat_devices LIMIT 0 FOR SHARE",
        ] {
            sqlx::query(query).execute(&pool).await?;
        }
        crate::dispatch::wire::verify(&pool).await?;
        self.commits = Some(pool);
        Ok(self)
    }
    pub async fn with_call_effects(mut self, url: &str) -> Result<Self> {
        ensure!(self.mutations.is_some(), "call effects require call mutation configuration");
        let pool = primary::connect(url, primary::Access::Write, 4).await?;
        let ready: bool = sqlx::query_scalar(
            "SELECT has_column_privilege('privchat_call_effects','lease_id','UPDATE')
             AND has_column_privilege('privchat_call_effects','lease_boot','UPDATE')
             AND has_column_privilege('privchat_call_effects','completed','UPDATE')
             AND has_column_privilege('privchat_calls','history_message_id','UPDATE')",
        ).fetch_one(&pool).await?;
        ensure!(ready, "missing call effect privileges");
        self.effects = Some(pool);
        Ok(self)
    }
    pub async fn with_rtc_settings(mut self, url: &str) -> Result<Self> {
        ensure!(self.mutations.is_some(), "RTC settings require call mutation configuration");
        let pool = primary::connect(url, primary::Access::Write, 2).await?;
        let ready: bool = sqlx::query_scalar(
            "SELECT has_column_privilege('privchat_component_config','settings','UPDATE')
             AND has_column_privilege('privchat_component_config','settings','INSERT')
             AND has_column_privilege('privchat_calls','document','SELECT')
             AND has_column_privilege('privchat_call_effects','completed','SELECT')",
        ).fetch_one(&pool).await?;
        ensure!(ready, "missing RTC settings privileges");
        self.rtc = Some(pool);
        Ok(self)
    }
    pub async fn with_call_peers(mut self, url: &str) -> Result<Self> {
        ensure!(self.mutations.is_some(), "peer signalling requires call mutation configuration");
        let pool = primary::connect(url, primary::Access::Write, 4).await?;
        let ready: bool = sqlx::query_scalar(
            "SELECT has_column_privilege('privchat_calls','document','UPDATE')
             AND has_column_privilege('privchat_call_peer_commands','fingerprint','INSERT')
             AND has_column_privilege('privchat_call_peer_events','payload','INSERT')
             AND has_column_privilege('privchat_call_peer_rates','count','UPDATE')",
        ).fetch_one(&pool).await?;
        ensure!(ready, "missing call peer privileges");
        self.peer = Some(pool);
        Ok(self)
    }
    pub async fn with_call_mutations(mut self, url: &str, config: crate::call_store::config::CallConfig) -> Result<Self> {
        config.validate()?;
        let pool = primary::connect(url, primary::Access::Write, 4).await?;
        let ready: bool = sqlx::query_scalar(
            "SELECT has_column_privilege('privchat_calls','document','UPDATE')
             AND has_column_privilege('privchat_call_commands','response','INSERT')
             AND has_table_privilege('privchat_call_effects','INSERT')
             AND has_sequence_privilege('privchat_call_effects_id_seq','USAGE')",
        ).fetch_one(&pool).await?;
        ensure!(ready, "missing call mutation privileges");
        self.mutations = Some((pool, config));
        Ok(self)
    }
    pub async fn with_call_invites(mut self, url: &str) -> Result<Self> {
        ensure!(self.mutations.is_some(), "call invitations require Logic RTC configuration");
        let pool = primary::connect(url, primary::Access::Write, 4).await?;
        let ready: bool = sqlx::query_scalar(
            "SELECT has_column_privilege('privchat_calls','document','INSERT')
             AND has_column_privilege('privchat_call_commands','response','INSERT')
             AND has_table_privilege('privchat_call_effects','INSERT')
             AND has_sequence_privilege('privchat_call_effects_id_seq','USAGE')",
        ).fetch_one(&pool).await?;
        ensure!(ready, "missing call invitation privileges");
        self.invites = Some(pool);
        Ok(self)
    }
    pub async fn with_call_sweep(mut self, url: &str) -> Result<Self> {
        let pool = primary::connect(url, primary::Access::Write, 2).await?;
        let ready: bool = sqlx::query_scalar(
            "SELECT has_column_privilege('privchat_calls','document','UPDATE')
             AND has_column_privilege('privchat_calls','state','UPDATE')
             AND has_column_privilege('privchat_calls','updated_at','UPDATE')
             AND has_table_privilege('privchat_call_effects','INSERT')
             AND has_sequence_privilege('privchat_call_effects_id_seq','USAGE')",
        ).fetch_one(&pool).await?;
        ensure!(ready, "missing call sweep privileges");
        self.sweep = Some(pool);
        Ok(self)
    }
    pub fn with_call_provider(mut self, provider: std::sync::Arc<dyn crate::call_push::CallPushProvider>) -> Result<Self> {
        ensure!(self.planner.is_some() || self.channels.is_some(), "call delivery requires a business writer");
        self.call_provider=Some(provider);
        Ok(self)
    }
    pub async fn with_login_writer(mut self, url: &str) -> Result<Self> {
        ensure!(self.history.is_some(), "standalone login writer requires dedicated history");
        let pool = primary::connect(url, primary::Access::Write, 8).await?;
        let ready: bool = sqlx::query_scalar(
            "SELECT NOT pg_is_in_recovery() AND current_setting('transaction_read_only')='off'
                AND has_table_privilege('privchat_login_logs','SELECT')
                AND has_table_privilege('privchat_login_logs','INSERT')
                AND has_table_privilege('privchat_login_notices','SELECT')
                AND has_table_privilege('privchat_login_notices','INSERT')
                AND has_table_privilege('privchat_login_notices','UPDATE')
                AND has_table_privilege('privchat_login_notices','DELETE')
                AND has_sequence_privilege('privchat_login_logs_log_id_seq','USAGE')")
            .fetch_one(&pool).await?;
        ensure!(ready && !sqlx::query_scalar::<_,bool>(crate::startup::HAS_RAFT_METADATA)
            .fetch_one(&pool).await?, "standalone audit writer unavailable");
        self.login_writer = Some(pool);
        Ok(self)
    }

    pub async fn with_channels(mut self, url: &str) -> Result<Self> {
        ensure!(self.planner.is_none(), "standalone channels conflict with Raft planning");
        let pool = primary::connect(url, primary::Access::Write, 8).await?;
        ensure!(!sqlx::query_scalar::<_,bool>(crate::startup::HAS_RAFT_METADATA)
            .fetch_one(&pool).await?, "standalone channels disabled on Raft database");
        sqlx::query("SELECT qr_key,username,display_name,avatar_url,user_type FROM privchat_users LIMIT 0").execute(&pool).await?;
        sqlx::query("SELECT qr_key FROM privchat_groups LIMIT 0").execute(&pool).await?;
        crate::identity::refresh::store::check_permissions(&pool, false).await?;
        Self::check_profile_reads(&pool).await?;
        for sql in [
            "SELECT * FROM privchat_commit_log LIMIT 0",
            "SELECT channel_id,current_pts FROM privchat_channel_pts LIMIT 0",
            "SELECT message_id,channel_id,sender_id,pts,message_type,content,metadata,reply_to_message_id,
                    created_at,deleted,revoked,revoked_at,revoked_by FROM privchat_messages LIMIT 0",
            "SELECT last_message_id,message_count,created_at,updated_at,server_latest_message_pts,
                    server_latest_message_id FROM privchat_channels LIMIT 0",
            "SELECT channel_id,channel_type,direct_user1_id,direct_user2_id,group_id,last_message_at,sync_version FROM privchat_channels LIMIT 0",
            "SELECT group_id,status,name,description,avatar_url,owner_id,member_count,created_at,updated_at,sync_version,allow_search,join_policy,allow_member_invite,allow_member_add_friend,all_muted,allow_member_post,forbid_forward,max_members,settings FROM privchat_groups LIMIT 0",
            "SELECT group_id,user_id,role,nickname,mute_until,joined_at,left_at,updated_at,sync_version FROM privchat_group_members LIMIT 0",
            "SELECT channel_id,user_id,left_at,nickname,permissions,mute_until,joined_at FROM privchat_channel_participants LIMIT 0",
            "SELECT channel_id,user_id,is_pinned,is_muted,is_hidden,unread_count,updated_at,sync_version FROM privchat_user_channels LIMIT 0",
        ] {
            sqlx::query(sql).execute(&pool).await?;
        }
        let ready: bool = sqlx::query_scalar(
            "SELECT has_sequence_privilege('privchat_channel_entity_sync_version_seq','USAGE')
                AND has_sequence_privilege('privchat_group_sync_version_seq','USAGE')
                AND (SELECT bool_and(has_column_privilege('privchat_groups',col,'UPDATE'))
                    FROM unnest(ARRAY['allow_search','join_policy','allow_member_invite','allow_member_add_friend','all_muted','allow_member_post','forbid_forward','description','settings','max_members','updated_at']) col)
                AND has_sequence_privilege('privchat_friend_sync_version_seq','USAGE')
                AND (SELECT bool_and(has_column_privilege('privchat_friendships',col,'INSERT'))
                    FROM unnest(ARRAY['user_id','friend_id','status','source','source_id','request_message','created_at','updated_at']) col)
                AND (SELECT bool_and(has_column_privilege('privchat_friendships',col,'UPDATE'))
                    FROM unnest(ARRAY['status','source','source_id','request_message','updated_at','alias']) col)
                AND (SELECT bool_and(has_column_privilege('privchat_blacklist',col,'INSERT'))
                    FROM unnest(ARRAY['user_id','blocked_user_id','reason','created_at']) col)
                AND has_column_privilege('privchat_blacklist','reason','UPDATE')
                AND has_table_privilege('privchat_blacklist','DELETE')
                AND has_sequence_privilege('privchat_channels_channel_id_seq','USAGE')
                AND (SELECT bool_and(has_column_privilege('privchat_channels',col,'INSERT'))
                    FROM unnest(ARRAY['channel_id','channel_type','direct_user1_id','direct_user2_id',
                        'create_source','create_source_id','created_at','updated_at','sync_version']) col)
                AND (SELECT bool_and(has_column_privilege('privchat_channel_participants',col,'INSERT'))
                    FROM unnest(ARRAY['channel_id','user_id','role','joined_at']) col)
                AND has_column_privilege('privchat_user_channels','unread_count','INSERT')
                AND has_column_privilege('privchat_user_channels','channel_id','INSERT')
                AND has_column_privilege('privchat_user_channels','user_id','INSERT')
                AND has_column_privilege('privchat_service_directory','revision','UPDATE')
                AND has_column_privilege('privchat_service_slots','ready','UPDATE')
                AND (SELECT bool_and(has_table_privilege(t,'SELECT')) FROM unnest(ARRAY[
                    'privchat_service_directory','privchat_service_slots','privchat_service_registrations']) t)
                AND (SELECT bool_and(has_column_privilege('privchat_user_channels',col,'UPDATE')
                    AND has_column_privilege('privchat_user_channels',col,'INSERT'))
                    FROM unnest(ARRAY['is_hidden','is_pinned','is_muted','updated_at','sync_version']) col)")
            .fetch_one(&pool).await?;
        ensure!(ready, "missing standalone channel privileges");
        crate::presence::link::verify(&pool).await?;
        self.channels = Some(pool);
        Ok(self)
    }

    pub async fn with_admin_reads(mut self, url: &str) -> Result<Self> {
        ensure!(self.planner.is_none(), "planner already handles administrative reads");
        let pool = primary::connect(url, primary::Access::Read, 4).await?;
        for sql in [
            "SELECT user_id,username,display_name,avatar_url,user_type,status FROM privchat_users LIMIT 0",
            "SELECT channel_id,channel_type,direct_user1_id,direct_user2_id,group_id,create_source,create_source_id FROM privchat_channels LIMIT 0",
            "SELECT group_id,user_id,left_at FROM privchat_group_members LIMIT 0",
        ] {
            sqlx::query(sql).execute(&pool).await?;
        }
        self.stats = Some(primary::message_counts(url).await?);
        self.admin_reads = Some(pool);
        Ok(self)
    }

    pub async fn with_history(mut self, url: &str) -> Result<Self> {
        ensure!(self.planner.is_none(), "login history already uses the planner");
        let pool = primary::connect(url, primary::Access::Read, 4).await?;
        sqlx::query("SELECT * FROM privchat_login_logs LIMIT 0").execute(&pool).await?;
        self.history = Some(pool);
        Ok(self)
    }

    async fn check_profile_reads(pool: &sqlx::PgPool) -> Result<()> {
        for sql in [
            "SELECT user_id,username,display_name,avatar_url,user_type,status,updated_at,sync_version,phone,email,privacy_settings FROM privchat_users LIMIT 0",
            "SELECT user_id,blocked_user_id,reason,created_at FROM privchat_blacklist LIMIT 0",
            "SELECT key,value FROM privchat_platform_settings LIMIT 0",
            "SELECT user_id,bot_user_id,status FROM privchat_bot_follow LIMIT 0",
            "SELECT user_id,friend_id,status,alias,request_message,source,source_id,created_at,updated_at,sync_version FROM privchat_friendships LIMIT 0",
            "SELECT channel_id,channel_type,direct_user1_id,direct_user2_id,group_id,create_source,create_source_id FROM privchat_channels LIMIT 0",
            "SELECT channel_id,user_id,left_at FROM privchat_channel_participants LIMIT 0",
            "SELECT group_id,user_id,left_at FROM privchat_group_members LIMIT 0",
        ] {
            sqlx::query(sql).execute(pool).await?;
        }
        Ok(())
    }

    pub async fn with_planner(mut self, url: &str) -> Result<Self> {
        ensure!(self.channels.is_none(), "Raft planning conflicts with standalone channels");
        ensure!(self.history.is_none() && self.admin_reads.is_none(), "planner includes login history and administrative reads");
        let pool = primary::connect(url, primary::Access::Write, 4).await?;
        crate::identity::refresh::store::check_permissions(&pool, true).await?;
        sqlx::query("SELECT qr_key,username,display_name,avatar_url,user_type,sync_version FROM privchat_users LIMIT 0")
            .execute(&pool).await?;
        Self::check_profile_reads(&pool).await?;
        sqlx::query("SELECT group_id,status,allow_search,join_policy,allow_member_invite,allow_member_add_friend,all_muted,allow_member_post,forbid_forward,max_members,settings,description,created_at,updated_at FROM privchat_groups LIMIT 0")
            .execute(&pool)
            .await?;
        sqlx::query("SELECT * FROM privchat_group_join_requests LIMIT 0")
            .execute(&self.pool)
            .await?;
        sqlx::query("SELECT group_id,status,join_policy,qr_key FROM privchat_groups LIMIT 0")
            .execute(&self.pool)
            .await?;
        sqlx::query("SELECT d.dedup_key,d.message_id,m.channel_id,m.sender_id,m.local_message_id,m.pts
            FROM privchat_message_dedup d LEFT JOIN privchat_messages m ON m.message_id=d.message_id LIMIT 0")
            .execute(&pool)
            .await?;
        let audit: bool = sqlx::query_scalar(
            "SELECT (SELECT bool_and(has_table_privilege('privchat_message_reactions',perm))
                FROM unnest(ARRAY['SELECT','INSERT','UPDATE','DELETE']) AS perm)
             AND has_table_privilege('privchat_message_dedup','DELETE')
             AND has_any_column_privilege('privchat_message_dedup','UPDATE')
                AND has_table_privilege('privchat_login_logs','SELECT')
                AND has_table_privilege('privchat_login_logs','INSERT')
                AND has_column_privilege('privchat_login_logs','notification_sent','UPDATE')
                AND has_column_privilege('privchat_login_logs','notification_method','UPDATE')
                AND has_column_privilege('privchat_login_logs','notification_sent_at','UPDATE')
                AND has_sequence_privilege('privchat_login_logs_log_id_seq','USAGE')"
        ).fetch_one(&pool).await?;
        ensure!(audit, "missing retention or login audit planner privileges");
        self.stats = Some(primary::message_counts(url).await?);
        crate::presence::link::verify(&pool).await?;
        crate::dispatch::wire::verify(&pool).await?;
        self.planner = Some(pool);
        Ok(self)
    }
    async fn check(
        &self,
        d: &Directory,
        who: &Principal,
        wire: &[u8],
        phase: &mut (&'static str, &'static str),
    ) -> Result<Vec<u8>> {
        use privchat_internal::{
            directory::Role, directory_link::moderation::Query, moderation::Moderation,
        };
        let (token, q) = Query::decode(wire)?;
        *phase = (
            match &q {
                Query::MessageCommit(_) | Query::GroupJoin(..) => "message_commit",
                Query::Difference(_) => "difference",
                Query::Stickers(_) => "stickers",
                Query::HistoryPage(_) => "history_page",
                Query::HistorySearch(_) => "history_search",
                Query::ProjectedMessage(_) => "projected_message",
                Query::PushDevice(..) => "push_device",
                Query::PushRead(_) => "push_read",
                Query::PushPreference(..) => "push_preference",
                Query::Accounts(_) => "accounts",
                Query::Administer(..) => "admin_account",
                Query::CreateAccount(..) => "create_account",
                Query::VerifyBuiltin(_) => "verify_builtin",
                Query::OwnProfile(..) => "own_profile",
                Query::BotFollow(..) => "bot_follow",
                Query::Reaction(..) => "reaction",
                Query::Revoke(..) => "revoke",
                Query::CommitGroup(..) => "commit_group",
                Query::StandaloneMember(..) => "standalone_member",
                Query::Catalog(..) => "channel_catalog",
                Query::Room(..) => "room",
                Query::AdminMessages(_) => "admin_messages",
                Query::MessageStats => "message_stats",
                Query::WriterReady(_) => "writer_ready",
                Query::CallPeer(..) => "call_peer",
                Query::Position(..) => "position",
                Query::Delivery(_) | Query::RecordDelivery(..) | Query::DispatchComplete(..) | Query::DispatchMaintenance(..) | Query::DispatchClaim(..) | Query::DispatchRecovery(..) | Query::DispatchBacklog(_) => "delivery",
                Query::Notices(_) | Query::StandaloneNotices(_) => "notice",
                Query::Channel(_, _) => "snapshot",
                Query::Heads(..) => "heads",
                Query::SystemSender(_) => "system_sender",
                Query::AccountDetail(_) => "account_detail",
                Query::DirectPolicy(..) | Query::PairPolicy(..) => "direct_policy",
                Query::DirectLookup(..) | Query::DirectRead(..) => "direct_lookup",
                Query::OpenDirect(..) => "open_direct",
                Query::WritePreference(..) => "write_preference",
                Query::Device(..) => "receipt_session",
                Query::SubmitReceipt(..) => "submit_receipt",
                Query::Receipt(..) | Query::ConfirmSend(_) => "receipt",
                Query::LegacyReceipt(..) => "legacy_receipt",
                Query::WireReceipt(..) => "wire_receipt",
                _ => "other",
            },
            "admission",
        );
        let _admission = self.admission.enter(&q).await?;
        phase.1 = "grant";
        d.require_live_reader(who, token, Role::Msg, &mut phase.1).await?;
        phase.1 = "lookup";
        let reads = crate::moderation::Reads(&self.pool);
        Ok(match q {
            Query::LegacyReceipt(sender, device, local) => {
                let pool = self.commits.as_ref().ok_or_else(|| anyhow::anyhow!("message commits disabled"))?;
                let row = crate::projected_receipt::legacy(pool, sender, device, local).await?
                    .map(privchat_internal::timeline::WireReceipt::Legacy);
                privchat_internal::directory_link::moderation::wire_reply(sender, device, local, row)
            }
            Query::WireReceipt(sender, device, local) => {
                let pool = self.planner.as_ref().ok_or_else(|| anyhow::anyhow!("receipt planner disabled"))?;
                let row = crate::projected_receipt::wire(pool, sender, device, local).await?;
                privchat_internal::directory_link::moderation::wire_reply(sender, device, local, row)
            }
            Query::ConfirmSend(proof) => {
                let pool = self.planner.as_ref().ok_or_else(|| anyhow::anyhow!("receipt planner disabled"))?;
                let confirmed = crate::projected_receipt::confirm_send(pool, proof).await?;
                let mut reply = vec![1, u8::from(confirmed)];
                if confirmed {
                    reply.extend_from_slice(&proof.frame());
                }
                reply
            }
            Query::SubmitReceipt(sender, device, local) => {
                let pool = self.commits.as_ref().ok_or_else(|| anyhow::anyhow!("message commits disabled"))?;
                let row = crate::projected_receipt::standalone(pool, sender, device, local).await?;
                privchat_internal::directory_link::moderation::receipt_reply(sender, device, local, row)
            }
            Query::Receipt(sender, device, local) => {
                let pool = self.planner.as_ref().ok_or_else(|| anyhow::anyhow!("receipt planner disabled"))?;
                let row = crate::projected_receipt::lookup(pool, sender, device, local).await?;
                privchat_internal::directory_link::moderation::receipt_reply(sender, device, local, row)
            }
            Query::Heads(user, ids) => {
                let pool = self.planner.as_ref().or(self.channels.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("heads reads disabled"))?;
                let heads = crate::channel::heads::visible(pool, &ids, user).await?;
                privchat_internal::directory_link::moderation::heads_reply(user, &ids, &heads)?
            }
            Query::PlatformSearch(0) => {
                let pool = self.planner.as_ref().or(self.commits.as_ref()).context("search policy unavailable")?;
                let enabled = crate::privacy::username_searchable(pool).await?.unwrap_or(true);
                vec![0, u8::from(enabled)]
            }
            Query::PlatformSearch(op) => {
                let pool = self.commits.as_ref().context("platform writer disabled")?;
                login_writer::commit_command(pool,d,who,token,login_writer::Command::PlatformSearch(op == 2)).await?
            }
            Query::PrivacyWrite(user,mask,values) => {
                let pool = self.commits.as_ref().context("privacy writer disabled")?;
                login_writer::commit_command(pool,d,who,token,login_writer::Command::Privacy(user,mask,values)).await?
            }
            Query::PrivacyPlan(user, mask, values) => {
                let pool = self.planner.as_ref().ok_or_else(|| anyhow::anyhow!("privacy planner disabled"))?;
                crate::privacy::plan::prepare(pool, user, mask, values).await?
            }
            Query::Privacy(user) => {
                let pool = self.planner.as_ref().or(self.commits.as_ref()).context("privacy reads disabled")?;
                let prefs = crate::privacy::load(pool, user as u64)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("missing privacy subject"))?;
                privchat_internal::directory_link::moderation::privacy_reply(user, prefs.flags())
            }
            Query::Position(channel, version) => {
                let pool = self.planner.as_ref().ok_or_else(|| anyhow::anyhow!("position planner disabled"))?;
                let (base, event) = crate::proposal::plan_position(pool, channel, version).await?;
                privchat_internal::directory_link::moderation::position_reply(channel, version, base, event)
            }
            Query::Notices(data) => {
                let pool = self
                    .planner
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("notification queue disabled"))?;
                crate::notices::serve(pool, token.lease, data).await?
            }
            Query::Delivery(request) => {
                let pool = self
                    .planner
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("delivery reads disabled"))?;
                crate::delivery::serve(pool, request).await?
            }
            Query::Read(request) if !matches!(request.task, privchat_internal::moderation::ReadTask::Preview { .. }) => {
                let pool = self.planner.as_ref().or(self.channels.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("badge reads disabled"))?;
                crate::read_cursor::work::serve(pool, request).await?
            }
            Query::Read(request) => {
                let pool = self
                    .planner
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("read planning disabled"))?;
                crate::read_cursor::work::serve(pool, request).await?
            }
            Query::Detail(request) => {
                let pool = self
                    .planner
                    .as_ref().or(self.channels.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("receipt reads disabled"))?;
                crate::channel::detail::serve(pool, request).await?
            }
            Query::GroupJoin(ids, true) => {
                let pool = self.planner.as_ref().ok_or_else(|| anyhow::anyhow!("planning disabled"))?;
                crate::membership::join_notice::subject_reply(
                    crate::membership::join_notice::plan_reply(pool, ids).await
                )?
            }
            Query::GroupJoin(ids, false) => {
                let pool = self.commits.as_ref().ok_or_else(|| anyhow::anyhow!("message commits disabled"))?;
                crate::membership::join_notice::subject_reply(
                    login_writer::commit_command(pool, d, who, token, login_writer::Command::GroupJoin(ids)).await
                )?
            }
            Query::RecordDelivery(q, channel) => {
                let pool = self.commits.as_ref().ok_or_else(|| anyhow::anyhow!("message commits disabled"))?;
                login_writer::commit_command(pool, d, who, token,
                    login_writer::Command::RecordDelivery(q, channel)).await?
            }
            Query::DispatchRecovery(regional, data) => {
                let pool = if regional { &self.planner } else { &self.commits };
                let pool = pool.as_ref().ok_or_else(|| anyhow::anyhow!("dispatch writer disabled"))?;
                login_writer::commit_command(pool, d, who, token,
                    login_writer::Command::DispatchRecovery(regional, data)).await?
            }
            Query::DispatchClaim(regional, event, limit, id) => {
                let pool = if regional { &self.planner } else { &self.commits };
                let pool = pool.as_ref().ok_or_else(|| anyhow::anyhow!("dispatch writer disabled"))?;
                login_writer::commit_command(pool, d, who, token,
                    login_writer::Command::DispatchClaim(regional, event, limit, id)).await?
            }
            Query::DispatchMaintenance(regional, op, limit) => {
                let pool = if regional { &self.planner } else { &self.commits };
                let pool = pool.as_ref().ok_or_else(|| anyhow::anyhow!("dispatch writer disabled"))?;
                login_writer::commit_command(pool, d, who, token,
                    login_writer::Command::DispatchMaintenance(regional, op, limit)).await?
            }
            Query::DispatchComplete(regional, data) => {
                let pool = if regional { &self.planner } else { &self.commits };
                let pool = pool.as_ref().ok_or_else(|| anyhow::anyhow!("dispatch writer disabled"))?;
                login_writer::commit_command(pool, d, who, token,
                    login_writer::Command::DispatchComplete(regional, data)).await?
            }
            Query::StandaloneNotices(data) => {
                let pool = self.commits.as_ref().ok_or_else(|| anyhow::anyhow!("message commits disabled"))?;
                login_writer::commit_command(pool, d, who, token,
                    login_writer::Command::StandaloneNotices(data)).await?
            }
            Query::MessageCommit(data) => {
                let pool = self.commits.as_ref().ok_or_else(|| anyhow::anyhow!("message commits disabled"))?;
                login_writer::commit_command(pool, d, who, token,
                    login_writer::Command::MessageCommit(data)).await?
            }
            Query::AdvanceRead(ids) => {
                let pool = self.channels.as_ref()
                    .ok_or_else(|| anyhow::anyhow!("standalone cursor writer disabled"))?;
                login_writer::commit_command(pool, d, who, token,
                    login_writer::Command::AdvanceRead(ids)).await?
            }
            Query::OpenDirect(left, right, source, source_id) => {
                let pool = self.channels.as_ref()
                    .ok_or_else(|| anyhow::anyhow!("standalone Direct disabled"))?;
                login_writer::commit_command(pool, d, who, token,
                    login_writer::Command::OpenDirect(left, right, source, source_id)).await?
            }
            Query::WritePreference(channel, user, op) => {
                let pool = self.channels.as_ref()
                    .ok_or_else(|| anyhow::anyhow!("standalone channel writes disabled"))?;
                login_writer::commit_command(pool, d, who, token,
                    login_writer::Command::Preference(channel, user, op)).await?
            }
            Query::RelationshipRead(data, regional) => {
                let pool = if regional { &self.planner } else { &self.channels };
                let pool = pool.as_ref().ok_or_else(|| anyhow::anyhow!("relationship reads disabled"))?;
                crate::relationship::read::serve(pool, data).await?
            }
            Query::DirectPolicy(a, b, regional, id) => {
                let pool = if regional { &self.planner } else { &self.channels };
                let pool = pool.as_ref().ok_or_else(|| anyhow::anyhow!("relationship reads disabled"))?;
                crate::relationship::policy::load(pool, a, b, Some(id)).await?.encode(a, b, Some(id))
            }
            Query::PairPolicy(a, b, regional, channel) => {
                let pool = if regional { &self.planner } else { &self.channels };
                let pool = pool.as_ref().ok_or_else(|| anyhow::anyhow!("relationship reads disabled"))?;
                let mut data = crate::relationship::policy::load(pool, a, b, channel).await?.encode(a, b, channel);
                // Older Msg versions perform a separate privacy read.
                if channel.is_some() { data.pop(); }
                data
            }
            Query::CallEffect(data, regional) => {
                let pool = self.effects.as_ref().ok_or_else(|| anyhow::anyhow!("call effects disabled"))?;
                let (_, config) = self.mutations.as_ref().ok_or_else(|| anyhow::anyhow!("call configuration missing"))?;
                login_writer::commit_command(pool,d,who,token,
                    login_writer::Command::CallEffect(data,regional,config)).await?
            }
            Query::CallRtc(data, regional) => {
                let pool = self.rtc.as_ref().ok_or_else(|| anyhow::anyhow!("RTC settings disabled"))?;
                let (_, config) = self.mutations.as_ref().ok_or_else(|| anyhow::anyhow!("call configuration missing"))?;
                login_writer::commit_command(pool,d,who,token,
                    login_writer::Command::CallRtc(data,regional,config)).await?
            }
            Query::CallPeer(data, regional) => {
                let pool = self.peer.as_ref().ok_or_else(|| anyhow::anyhow!("call peer disabled"))?;
                let (_, config) = self.mutations.as_ref().ok_or_else(|| anyhow::anyhow!("call configuration missing"))?;
                login_writer::commit_command(pool,d,who,token,
                    login_writer::Command::CallPeer(data,regional,config)).await?
            }
            Query::CallMutation(data, regional) => {
                let (pool, config) = self.mutations.as_ref().ok_or_else(|| anyhow::anyhow!("call mutations disabled"))?;
                login_writer::commit_command(pool,d,who,token,
                    login_writer::Command::CallMutation(data,regional,config)).await?
            }
            Query::CallInvite(data, regional) => {
                let pool = self.invites.as_ref().ok_or_else(|| anyhow::anyhow!("call invitations disabled"))?;
                let (_, config) = self.mutations.as_ref().ok_or_else(|| anyhow::anyhow!("call configuration missing"))?;
                login_writer::commit_command(pool,d,who,token,
                    login_writer::Command::CallInvite(data,regional,config)).await?
            }
            Query::CallRead(regional, actor, call) => {
                let pool = self.sweep.as_ref().ok_or_else(|| anyhow::anyhow!("call writer disabled"))?;
                login_writer::commit_command(pool, d, who, token,
                    login_writer::Command::CallRead(regional, actor, call)).await?
            }
            Query::DispatchBacklog(regional) => {
                let pool = if regional { &self.planner } else { &self.commits };
                let pool = pool.as_ref().ok_or_else(|| anyhow::anyhow!("dispatch sampling disabled"))?;
                crate::dispatch::backlog::serve(pool, regional).await?
            }
            Query::WriterReady(regional) => {
                let pool = if regional { &self.planner } else { &self.commits };
                let pool = pool.as_ref().ok_or_else(|| anyhow::anyhow!("writer disabled"))?;
                login_writer::commit_command(pool, d, who, token,
                    login_writer::Command::WriterReady(regional)).await?
            }
            Query::ExpireClientKeys(regional) => {
                let _permit = self.retention_permit.try_acquire()?;
                let pool = if regional { &self.planner } else { &self.commits };
                let pool = pool.as_ref().ok_or_else(|| anyhow::anyhow!("retention writer disabled"))?;
                login_writer::commit_command(pool, d, who, token,
                    login_writer::Command::ExpireClientKeys(regional)).await?
            }
            Query::CallSweep(regional) => {
                let pool = self.sweep.as_ref().ok_or_else(|| anyhow::anyhow!("call sweep disabled"))?;
                let _permit = self.sweep_permit.try_acquire()?;
                login_writer::commit_command(pool,d,who,token,
                    login_writer::Command::Sweep(regional,None)).await?;
                let mut changed = 0u8;
                for id in crate::call_store::sweep_candidates(pool).await? {
                    let outcome = login_writer::commit_command(pool,d,who,token,
                        login_writer::Command::Sweep(regional,Some(id))).await?;
                    changed += outcome[0];
                }
                vec![1,regional as u8,53,changed]
            }
            Query::CallDelivery(regional, attempts) => {
                use privchat_protocol::rpc::call::CallPushPlatform;
                let pool = if regional { self.planner.as_ref() } else { self.channels.as_ref() }
                    .ok_or_else(|| anyhow::anyhow!("call delivery writer unavailable"))?;
                let provider = self.call_provider.as_ref().ok_or_else(|| anyhow::anyhow!("call push disabled"))?;
                if attempts == 0 {
                    let apns = provider.supports(CallPushPlatform::ApnsVoip) as u8;
                    let fcm = provider.supports(CallPushPlatform::Fcm) as u8;
                    vec![1,regional as u8,0,apns | (fcm<<1)]
                } else {
                    let _permit = self.call_permit.try_acquire()?;
                    login_writer::commit_command(pool, d, who, token,
                        login_writer::Command::CallDelivery(provider.as_ref(),regional,attempts)).await?
                }
            }
            Query::CallBinding(data, regional) => {
                let pool = if regional { self.planner.as_ref() } else { self.channels.as_ref() }
                    .ok_or_else(|| anyhow::anyhow!("call push binding disabled"))?;
                login_writer::commit_command(pool, d, who, token,
                    login_writer::Command::CallBinding(data,regional)).await?
            }
            Query::Refresh(data, 99) => {
                let pool = self.channels.as_ref().context("refresh writes disabled")?;
                login_writer::commit_command(pool, d, who, token, login_writer::Command::Refresh(data)).await?
            }
            Query::Refresh(data, method) => {
                let pool = match method {
                    98 => self.planner.as_ref().or(self.channels.as_ref()),
                    100 => self.planner.as_ref(),
                    _ => None,
                }.context("refresh operation disabled")?;
                crate::identity::refresh::store::serve(pool, data, method).await?
            }
            Query::DeviceCommand(data, true) => {
                let pool = self.planner.as_ref().ok_or_else(|| anyhow::anyhow!("device planner disabled"))?;
                crate::identity::device::command::plan(pool, data).await?
            }
            Query::DeviceCommand(data, false) => {
                let pool = self.channels.as_ref().ok_or_else(|| anyhow::anyhow!("device writes disabled"))?;
                login_writer::commit_command(pool, d, who, token, login_writer::Command::Device(data)).await?
            }
            Query::Relationship(data, true) => {
                let pool = self.planner.as_ref().ok_or_else(|| anyhow::anyhow!("relationship planner disabled"))?;
                crate::relationship::command::plan(pool, data).await?
            }
            Query::Relationship(data, false) => {
                let pool = self.channels.as_ref().ok_or_else(|| anyhow::anyhow!("relationship writes disabled"))?;
                login_writer::commit_command(pool, d, who, token, login_writer::Command::Relationship(data)).await?
            }
            Query::Difference(data) => {
                let pool = self.planner.as_ref().or(self.channels.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("difference disabled"))?;
                crate::difference::serve(pool, data, self.planner.is_some()).await?
            }
            Query::Stickers(key) => crate::sticker::serve(key)?,
            Query::HistoryPage(data) => {
                let pool = self.planner.as_ref().or(self.channels.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("history pages disabled"))?;
                crate::history_page::serve(pool, data).await?
            }
            Query::HistorySearch(data) => {
                let pool = self.planner.as_ref().or(self.channels.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("history search disabled"))?;
                crate::message_search::serve(pool, data).await?
            }
            Query::AccountSearch(viewer, query) => {
                let pool = self.planner.as_ref().or(self.channels.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("account search disabled"))?;
                crate::channel::account_search::serve(pool, viewer, query).await?
            }
            Query::DeviceSession(user, device) => {
                let pool = self.planner.as_ref().or(self.channels.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("device session reads disabled"))?;
                let row = crate::identity::device::session(pool, user, device).await?;
                privchat_internal::directory_link::moderation::device_session_reply(user, device, row)
            }
            Query::AdminDevices(request) => {
                let pool = self.planner.as_ref().or(self.channels.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("device admin reads disabled"))?;
                crate::channel::device_list::serve_admin(pool, request).await?
            }
            Query::DeviceList(user) => {
                let pool = self.planner.as_ref().or(self.channels.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("device reads disabled"))?;
                crate::channel::device_list::serve(pool, user).await?
            }
            Query::AccountDetail(query) => {
                let pool = self.planner.as_ref().or(self.channels.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("account detail reads disabled"))?;
                crate::channel::account_detail::serve(pool, query).await?
            }
            Query::Entities(query) => {
                let pool = self.planner.as_ref().or(self.channels.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("entity reads disabled"))?;
                crate::channel::entities::serve(pool, query).await?
            }
            Query::Cursors(user, since, scope, limit) => {
                let pool = self
                    .planner
                    .as_ref().or(self.channels.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("cursor reads disabled"))?;
                crate::channel::cursors::serve(pool, user, since, scope, limit).await?
            }
            Query::ChannelIndex(user, after) => {
                let pool = self
                    .planner
                    .as_ref()
                    .or(self.channels.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("channel reads disabled"))?;
                crate::channel::index::serve(pool, user, after).await?
            }
            Query::StandaloneMember(data) => {
                let pool = self.commits.as_ref().context("membership writes disabled")?;
                login_writer::commit_command(pool, d, who, token, login_writer::Command::StandaloneMember(data)).await?
            }
            Query::Catalog(data, regional) => {
                let pool = if regional { &self.planner } else { &self.channels };
                crate::channel::catalog::serve(pool.as_ref().context("catalog reads disabled")?, data).await?
            }
            Query::Room(data, method) => {
                let pool = if matches!(method, 112 | 114) { &self.planner } else { &self.commits };
                let pool = pool.as_ref().context("Room authority disabled")?;
                if matches!(method, 111 | 112) {
                    let mut conn = pool.acquire().await?;
                    crate::channel::room::serve(&mut conn, data, method).await?
                } else {
                    login_writer::commit_command(pool, d, who, token, login_writer::Command::Room(data, method)).await?
                }
            }
            Query::Pin(data, regional) => {
                let pool = if regional { &self.planner } else { &self.commits };
                login_writer::commit_command(pool.as_ref().context("pin writer disabled")?,
                    d, who, token, login_writer::Command::Pin(data, regional)).await?
            }
            Query::GroupProfile(data, false) => {
                let pool = self.planner.as_ref().context("group profile planner disabled")?;
                crate::channel::profile::plan_reply(pool, data).await?
            }
            Query::GroupProfile(data, true) => {
                let pool = self.commits.as_ref().context("group profile writes disabled")?;
                login_writer::commit_command(pool, d, who, token, login_writer::Command::GroupProfile(data)).await?
            }
            Query::UserQr(data, false) => {
                let pool = self.planner.as_ref().or(self.channels.as_ref()).context("user QR reads disabled")?;
                crate::channel::user_qr::read_reply(pool, data, self.planner.is_some()).await?
            }
            Query::UserQr(data, true) => {
                let pool = self.commits.as_ref().context("user QR writes disabled")?;
                login_writer::commit_command(pool, d, who, token, login_writer::Command::UserQr(data)).await?
            }
            Query::GroupQr(data, false) => {
                let pool = self.planner.as_ref().or(self.channels.as_ref()).context("group QR reads disabled")?;
                crate::channel::qr::read_reply(pool, data).await?
            }
            Query::GroupQr(data, true) => {
                let pool = self.commits.as_ref().context("group QR writes disabled")?;
                login_writer::commit_command(pool, d, who, token, login_writer::Command::GroupQr(data)).await?
            }
            Query::GroupWrite(data) => {
                let pool = self.channels.as_ref().ok_or_else(|| anyhow::anyhow!("group writes disabled"))?;
                login_writer::commit_command(pool, d, who, token, login_writer::Command::GroupWrite(data)).await?
            }
            Query::GroupRead(ids) => {
                let pool = self.planner.as_ref().or(self.channels.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("group reads disabled"))?;
                crate::channel::policy::serve(pool, ids).await?
            }
            Query::Channel(channel, sender) => {
                let pool = self
                    .planner
                    .as_ref()
                    .or(self.channels.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("channel reads disabled"))?;
                crate::channel::snapshot::serve(pool, channel, sender).await?
            }
            Query::ProjectedMessage(data) => {
                let pool = self.commits.as_ref().or(self.planner.as_ref()).context("message reads disabled")?;
                crate::message_commit::wire::lookup::serve(pool, data).await?
            }
            Query::PushDevice(data, kind) => {
                let pool = match kind {
                    142 => self.commits.as_ref().or(self.planner.as_ref()),
                    143 => self.commits.as_ref(),
                    144 | 145 => self.planner.as_ref(),
                    _ => None,
                }.context("push device operation disabled")?;
                if matches!(kind, 143 | 145) {
                    login_writer::commit_command(pool, d, who, token,
                        login_writer::Command::PushDevice(data, kind)).await?
                } else {
                    crate::identity::push::registration::local(pool, data, kind).await?
                }
            }
            Query::PushRead(data) => {
                let pool = self.commits.as_ref().or(self.planner.as_ref()).context("push reads disabled")?;
                crate::identity::push::context::serve(pool, data).await?
            }
            Query::PushPreference(data, 138) => {
                let pool = self.commits.as_ref().context("preference writer disabled")?;
                login_writer::commit_command(pool,d,who,token,login_writer::Command::PushPreference(data)).await?
            }
            Query::PushPreference(data, kind) => {
                let pool = match kind {
                    137 => self.commits.as_ref().or(self.planner.as_ref()),
                    139 => self.planner.as_ref(),
                    _ => None,
                }.context("preference operation disabled")?;
                crate::identity::push::preference::local(pool, data, kind).await?
            }
            Query::Accounts(data) => {
                let pool = self.commits.as_ref().or(self.planner.as_ref()).context("account reads disabled")?;
                crate::identity::account::read::serve(pool,data).await?
            }
            Query::Administer(data,true) => {
                let pool = self.planner.as_ref().context("account planner disabled")?;
                let mut tx = pool.begin().await?;
                let reply = crate::identity::account::admin::serve(&mut tx,data,true).await?;
                tx.rollback().await?;
                reply
            }
            Query::Administer(data,false) => {
                let pool = self.commits.as_ref().context("account writer disabled")?;
                login_writer::commit_command(pool,d,who,token,login_writer::Command::Administer(data)).await?
            }
            Query::CreateAccount(data,true) => {
                let pool = self.planner.as_ref().context("account planner disabled")?;
                let mut tx = pool.begin().await?;
                let reply = crate::identity::create::serve(&mut tx,data,true).await?;
                tx.rollback().await?;
                reply
            }
            Query::CreateAccount(data,false) => {
                let pool = self.commits.as_ref().context("account writer disabled")?;
                login_writer::commit_command(pool,d,who,token,login_writer::Command::CreateAccount(data)).await?
            }
            Query::VerifyBuiltin(data) => {
                let pool = self.commits.as_ref().or(self.planner.as_ref()).context("credential verification disabled")?;
                let reply = crate::identity::account::credential::serve(pool, data).await?;
                d.require_live_reader(who, token, Role::Msg, &mut phase.1).await?;
                reply
            }
            Query::OwnProfile(data,true) => {
                let pool = self.planner.as_ref().context("profile planner disabled")?;
                crate::identity::account::profile::preview(pool,data).await?
            }
            Query::OwnProfile(data,false) => {
                let pool = self.commits.as_ref().context("profile writer disabled")?;
                login_writer::commit_command(pool,d,who,token,login_writer::Command::OwnProfile(data)).await?
            }
            Query::BotFollow(data,true) => {
                let pool = self.planner.as_ref().context("bot planner disabled")?;
                crate::channel::bot::preview(pool,data).await?
            }
            Query::BotFollow(data,false) => {
                let pool = self.commits.as_ref().context("bot writer disabled")?;
                login_writer::commit_command(pool,d,who,token,login_writer::Command::BotFollow(data)).await?
            }
            Query::Reaction(data,122) => {
                let pool = self.commits.as_ref().context("reaction writer disabled")?;
                login_writer::commit_command(pool,d,who,token,login_writer::Command::Reaction(data)).await?
            }
            Query::Reaction(data,method) => {
                let pool = self.planner.as_ref().or(self.commits.as_ref()).context("reaction reads disabled")?;
                anyhow::ensure!(method == 124 || self.planner.is_some(), "planner disabled");
                crate::message_commit::reaction::preview(pool,data,method).await?
            }
            Query::Revoke(data,true) => {
                let pool=self.planner.as_ref().context("revoke planner disabled")?;
                crate::message_commit::revoke::preview(pool,data).await?
            }
            Query::Revoke(data,false) => {
                let pool=self.commits.as_ref().context("revoke writer disabled")?;
                login_writer::commit_command(pool,d,who,token,login_writer::Command::Revoke(data)).await?
            }
            Query::CommitGroup(data) => {
                let pool = self.commits.as_ref().context("group writer disabled")?;
                login_writer::commit_command(pool, d, who, token, login_writer::Command::CommitGroup(data)).await?
            }
            Query::CreateGroup(data) => {
                let pool = self
                    .planner
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("planning disabled"))?;
                crate::channel::GroupIntent::serve(pool, data).await?
            }
            Query::AdminMessages(data) => {
                let pool = self.stats.as_ref()
                    .ok_or_else(|| anyhow::anyhow!("administrative reads disabled"))?;
                crate::admin_messages::serve(pool, data).await?
            }
            Query::MessageStats => {
                let pool = self.stats.as_ref()
                    .ok_or_else(|| anyhow::anyhow!("administrative reads disabled"))?;
                crate::message_stats::read(pool).await?.encode()
            }
            Query::SystemSender(data) => {
                let pool = self.admin_reads.as_ref().or(self.planner.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("administrative reads disabled"))?;
                crate::identity::system_sender::serve(pool, data).await?
            }
            Query::AdminRecipients(id) => {
                let pool = self.admin_reads.as_ref().or(self.planner.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("administrative reads disabled"))?;
                crate::channel::snapshot::serve_recipients(pool, id).await?
            }
            Query::Preference(channel, user, op) => {
                let pool = self.planner.as_ref().ok_or_else(|| anyhow::anyhow!("planner disabled"))?;
                crate::channel::preference::serve(pool, channel, user, op).await?
            }
            Query::DirectLookup(left, right) => {
                let pool = self.admin_reads.as_ref().or(self.planner.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("administrative reads disabled"))?;
                let id = crate::channel::lookup_direct(pool, left, right).await?;
                privchat_internal::directory_link::moderation::direct_lookup_reply(left, right, id)?
            }
            Query::ReadyDirect(left, right, _, _) => {
                let pool = self.planner.as_ref().ok_or_else(|| anyhow::anyhow!("planning disabled"))?;
                crate::channel::DirectRow::ready_reply(pool, left, right).await?
            }
            Query::DirectRead(left, right, id) => {
                let pool = self
                    .planner
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("planning disabled"))?;
                crate::channel::DirectRow::read(pool, left, right, id)
                    .await?
                    .reply()?
            }
            Query::Direct(left, right, source, source_id) => {
                let pool = self
                    .planner
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("planning disabled"))?;
                crate::channel::DirectPlan::preview(pool, left, right, source, source_id)
                    .await?
                    .reply(left, right)?
            }
            Query::Device(sender, version, device) => {
                let pool = self.planner.as_ref().or(self.commits.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("receipt session checks disabled"))?;
                let mut tx = pool.begin().await?;
                let active =
                    crate::proposal::session_active(&mut tx, sender, device, version).await?;
                tx.rollback().await?;
                vec![1, u8::from(active)]
            }
            Query::Refusal(channel, sender) => {
                let pool = self
                    .planner
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("planning disabled"))?;
                let version = crate::proposal::confirmed_refusal(pool, channel, sender).await?;
                let mut reply = vec![1];
                reply.extend_from_slice(&version.to_be_bytes());
                reply
            }
            Query::LoginClaim => {
                let pool = self.planner.as_ref().ok_or_else(|| anyhow::anyhow!("login claims disabled"))?;
                crate::identity::login::planning::claim_notices(pool).await?
            }
            Query::LoginWrite(data) => {
                let pool = self.login_writer.as_ref().ok_or_else(|| anyhow::anyhow!("login writer disabled"))?;
                login_writer::commit(pool, d, who, token, data).await?
            }
            Query::Presence(data, regional) => {
                let pool = if regional { &self.planner } else { &self.channels };
                let pool = pool.as_ref().ok_or_else(|| anyhow::anyhow!("presence mode disabled"))?;
                let request = crate::presence::link::Request::decode(data)?;
                if request.writes() {
                    login_writer::commit_command(pool, d, who, token,
                        login_writer::Command::Presence(request, regional)).await?
                } else {
                    request.read(pool).await?
                }
            }
            Query::LoginHistory(data) => {
                let pool = self.history.as_ref().or(self.planner.as_ref())
                    .ok_or_else(|| anyhow::anyhow!("audit lookup disabled"))?;
                crate::identity::login::history::serve(pool, data).await?
            }
            Query::LoginPlan(data) => {
                let pool = self.planner.as_ref().ok_or_else(|| anyhow::anyhow!("login planning disabled"))?;
                crate::identity::login::planning::serve(pool, data).await?
            }
            Query::Approval(data) => {
                let pool = self.planner.as_ref().or(self.commits.as_ref()).context("approval disabled")?;
                crate::approval::serve(pool, data).await?
            }
            Query::ApprovalWrite(data) => {
                let pool = self.commits.as_ref().context("approval writes disabled")?;
                login_writer::commit_command(pool, d, who, token, login_writer::Command::ApprovalWrite(data)).await?
            }
            Query::Membership(channel, user, data) => {
                let pool = self
                    .planner
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("planning disabled"))?;
                crate::membership::Membership::extended_preflight(pool, channel, user, data).await?
            }
            Query::Plan(channel, user, action) => {
                let pool = self
                    .planner
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("planning disabled"))?;
                let plan = crate::membership::Membership::moderation_preflight(
                    pool, channel, user, action,
                )
                .await?;
                privchat_internal::directory_link::moderation::encode_plan(plan)
            }
            Query::Until(channel, sender) => match reads.ordinary_until(channel, sender).await? {
                Some(until) => {
                    let mut v = vec![1];
                    v.extend_from_slice(&until.to_be_bytes());
                    v
                }
                None => vec![2],
            },
            Query::Claim(sender, device, id, legacy) => {
                let key = legacy.then(|| format!("client:{sender}:{device}:{id}"));
                vec![
                    if reads.claimed(sender, device, id, key.as_deref()).await? {
                        1
                    } else {
                        2
                    },
                ]
            }
        })
    }
}

struct Handler {
    catalog_links: catalog::Links,
    catalog_tasks: Arc<Semaphore>,
    projection: Option<crate::remote_projection::Service>,
    moderation: Option<Arc<ModerationService>>,
    lookup_tasks: Arc<Semaphore>,
    publication: Option<PublicationService>,
    directory: Directory,
    allowed: HashMap<[u8; 32], Principal>,
    peers: Mutex<HashMap<SessionId, Principal>>,
    permits: Semaphore,
}

impl Handler {
    async fn dispatch(&self, who: &Principal, request: Request) -> Result<Answer> {
        let d = &self.directory;
        Ok(match request.call {
            Call::Identity => Answer::Identity {
                version: d.version().await?,
                cluster: d.cluster().to_owned(),
                role: who.role,
                node: who.node.clone(),
                address: who.address,
            },
            Call::LogicRoutes(token) => {
                d.require_gate(who, token).await?;
                Answer::LogicRoutes(self.catalog_publication())
            }
            Call::Version => Answer::Version(d.version().await?),
            Call::Register {
                epoch,
                boot,
                previous,
            } => match d
                .register_or_prove(who, epoch, boot, request.id, previous)
                .await?
            {
                crate::directory::Registration::Live(grant) => Answer::Granted(grant),
                crate::directory::Registration::ExpiredProof(token) => Answer::ExpiredProof(token),
            },
            Call::Renew { token, seq, ready } => {
                Answer::Granted(d.renew(who, token, seq, ready).await?)
            }
            Call::Discover { token, role, from } => {
                Answer::Directory(d.discover(who, token, role, from).await?)
            }
            Call::Drain(t) => Answer::Withdrawn(d.drain(who, t).await?),
            Call::Unregister(t) => Answer::Withdrawn(d.unregister(who, t).await?),
        })
    }
}

#[async_trait::async_trait]
impl SessionHandler for Handler {
    async fn on_connected(&self, id: SessionId, info: ConnectionInfo) {
        let Some(cert) = info.tcp_peer_certificate else {
            return;
        };
        let key: [u8; 32] = Sha256::digest(cert.as_ref()).into();
        if let Some(who) = self.allowed.get(&key) {
            self.peers.lock().unwrap().insert(id, who.clone());
        }
    }
    async fn on_disconnected(&self, id: SessionId, _: CloseReason) {
        self.peers.lock().unwrap().remove(&id);
        self.catalog_links.clear(id);
    }
    async fn on_message(&self, _: SessionId, _: Packet, _: SessionSender) {}
    async fn on_request(&self, id: SessionId, packet: Packet, reply: Responder) {
        if let Some(service) = &self.projection {
            use privchat_internal::{
                directory_link::{
                    admissions::{HEADER as ADMISSIONS, settlement::HEADER as SETTLE, permit::HEADER as PERMIT},
                    bootstrap::HEADER as BOOTSTRAP,
                    projection::{HEADER, RECOVER},
                },
                ports::FenceLost,
                trace_header,
            };
            let (selector, trace) = if let Ok(t) = trace_header::decode(HEADER, packet.metadata()) {
                (HEADER, t)
            } else if let Ok(t) = trace_header::decode(RECOVER, packet.metadata()) {
                (RECOVER, t)
            } else if let Ok(t) = trace_header::decode(BOOTSTRAP, packet.metadata()) {
                (BOOTSTRAP, t)
            } else if let Ok(t) = trace_header::decode(ADMISSIONS, packet.metadata()) {
                (ADMISSIONS, t)
            } else if let Ok(t) = trace_header::decode(SETTLE, packet.metadata()) {
                (SETTLE, t)
            } else if let Ok(t) = trace_header::decode(PERMIT, packet.metadata()) {
                (PERMIT, t)
            } else {
                return;
            };
            let Some(who) = self.peers.lock().unwrap().get(&id).cloned() else {
                return;
            };
            let call = async {
                if selector == PERMIT {
                    return service.permit(&self.directory, &who, packet.payload()).await;
                }
                if selector == SETTLE {
                    return service.settle(&self.directory, &who, packet.payload()).await;
                }
                if selector == ADMISSIONS {
                    return service.recover_admissions(&self.directory, &who, packet.payload()).await;
                }
                if selector == BOOTSTRAP {
                    return service
                        .bootstrap(&self.directory, &who, packet.payload())
                        .await;
                }
                if selector == RECOVER {
                    return service
                        .recover(&self.directory, &who, packet.payload())
                        .await;
                }
                let (index, term) = service
                    .apply(&self.directory, &who, packet.payload())
                    .await?;
                let mut b = vec![1];
                b.extend_from_slice(&index.to_be_bytes());
                b.extend_from_slice(&term.to_be_bytes());
                Ok(b)
            };
            let response = match self.permits.try_acquire() {
                Ok(_permit) => match tokio::time::timeout(std::time::Duration::from_secs(65), call)
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("projection handler timeout")))
                {
                    Ok(reply) => reply,
                    Err(e) => {
                        tracing::warn!(traceId=%trace.simple(),error=%e,"projection refused");
                        if e.is::<FenceLost>() {
                            vec![2]
                        } else {
                            vec![0]
                        }
                    }
                },
                Err(_) => vec![0],
            };
            if let Ok(h) = trace_header::encode(selector, trace) {
                let _ = tokio::time::timeout(
                    DEADLINE,
                    reply.respond_with_options(response, msgtrans::SendOptions::new().metadata(h)),
                )
                .await;
            }
            return;
        }
        use privchat_internal::directory_link::moderation::HEADER as MODERATION;
        use privchat_internal::{directory_link::PUBLICATION, trace_header};
        if packet.metadata().starts_with(privchat_internal::directory_link::catalog::HEADER) {
            return self.catalog_call(id, packet, reply).await;
        }
        if let Ok(trace) = trace_header::decode(MODERATION, packet.metadata()) {
            let who = self.peers.lock().unwrap().get(&id).cloned();
            use privchat_internal::directory_link::moderation::Query;
            let budget = if matches!(Query::decode(packet.payload()), Ok((_, Query::MessageCommit(_) | Query::Revoke(..) | Query::Reaction(..) | Query::BotFollow(..) | Query::ProjectedMessage(_) | Query::PushDevice(..) | Query::PushPreference(..) | Query::Accounts(_) | Query::Administer(..) | Query::CreateAccount(..) | Query::VerifyBuiltin(_) | Query::OwnProfile(..) | Query::GroupJoin(..) | Query::MessageStats | Query::AdminMessages(_) | Query::HistorySearch(_) | Query::HistoryPage(_) | Query::Difference(_)))) || packet.payload().len() <= 329 &&
                matches!(Query::decode(packet.payload()), Ok((_, Query::CallDelivery(_, 1..=8) | Query::CallSweep(_) | Query::ExpireClientKeys(_) | Query::CallEffect(..)))) {
                std::time::Duration::from_secs(4)
            } else {
                std::time::Duration::from_millis(400)
            };
            // msgtrans awaits on_request on the session actor. Do not make
            // unrelated channel reads wait behind a blocked delivery query.
            // Acquire before spawning and retain through the correlated reply.
            let Ok(header) = trace_header::encode(MODERATION, trace) else {
                return;
            };
            let options = msgtrans::SendOptions::new().metadata(header);
            let (Some(service), Some(who), Ok(task)) = (
                self.moderation.clone(),
                who,
                self.lookup_tasks.clone().try_acquire_owned(),
            ) else {
                let _ = tokio::time::timeout(budget, reply.respond_with_options(vec![0], options))
                    .await;
                return;
            };
            let deadline = tokio::time::Instant::now() + budget;
            let directory = self.directory.clone();
            tokio::spawn(async move {
                let _task = task;
                let mut phase = ("other", "decode");
                let result = tokio::time::timeout_at(
                    deadline,
                    service.check(&directory, &who, packet.payload(), &mut phase),
                )
                .await;
                let outcome = match &result {
                    Ok(Ok(_)) => "ok",
                    Ok(Err(_)) => "refused",
                    Err(_) => "timeout",
                };
                let response = result.ok().and_then(Result::ok);
                tracing::debug!(traceId=%trace.simple(),operation=phase.0,stage=phase.1,outcome,"moderation lookup");
                if response.is_none() && (std::env::var_os("PRIVCHAT_SUBMIT_TIMING").is_some()
                    || std::env::var_os("PRIVCHAT_LOOKUP_FAILURES").is_some()) {
                    eprintln!("logic_read_failure {} {} {}", phase.0, phase.1, outcome);
                }
                // The transport acknowledgement here covers response enqueue.
                // Only the caller can measure receipt of the complete frame.
                let timing = phase.0 == "call_peer"
                    && std::env::var_os("PRIVCHAT_SUBMIT_TIMING").is_some();
                let size = response.as_ref().map_or(0, Vec::len);
                let prepared = tokio::time::Instant::now();
                let sent = tokio::time::timeout(
                    budget,
                    reply.respond_with_options(response.unwrap_or_else(|| vec![0]), options),
                )
                .await;
                if timing {
                    eprintln!("logic_peer_timing traceId={} prepare_us={} enqueue_us={} bytes={} outcome={} queued={}",
                        trace.simple(), prepared.saturating_duration_since(deadline - budget).as_micros(),
                        prepared.elapsed().as_micros(), size, outcome, matches!(sent, Ok(Ok(_))));
                }
            });
            return;
        }
        use privchat_internal::directory_link::claim::HEADER as CLAIM;
        use privchat_internal::directory_link::issuance::HEADER as ISSUE;
        use privchat_internal::directory_link::publish::{HEADER as PUBLISH, RETIRE};
        use privchat_internal::directory_link::download::HEADER as DOWNLOAD;
        let request = [ISSUE, PUBLISH, CLAIM, DOWNLOAD, RETIRE].into_iter().find_map(|selector| {
            trace_header::decode(selector, packet.metadata())
                .ok()
                .map(|t| (selector, t))
        });
        if let Some((selector, trace)) = request {
            let who = self.peers.lock().unwrap().get(&id).cloned();
            let response = match (&self.publication, who) {
                (Some(service), Some(who)) => tokio::time::timeout(DEADLINE / 2, async {
                    if selector == RETIRE {
                        service.retire_s3(&self.directory, &who, packet.payload()).await
                    } else if selector == DOWNLOAD {
                        service.download(&self.directory, &who, packet.payload()).await
                    } else if selector == CLAIM {
                        service.claim(&self.directory, &who, packet.payload()).await
                    } else if selector == ISSUE {
                        service.issue(&self.directory, &who, packet.payload()).await
                    } else {
                        service
                            .publish(&self.directory, &who, packet.payload())
                            .await
                    }
                })
                .await
                .ok()
                .and_then(Result::ok),
                _ => None,
            };
            if let Ok(h) = trace_header::encode(selector, trace) {
                let _ = tokio::time::timeout(
                    DEADLINE / 2,
                    reply.respond_with_options(
                        response.unwrap_or_else(|| vec![0]),
                        msgtrans::SendOptions::new().metadata(h),
                    ),
                )
                .await;
            }
            return;
        }
        if let Ok(trace) = trace_header::decode(PUBLICATION, packet.metadata()) {
            let who = self.peers.lock().unwrap().get(&id).cloned();
            let result = match (&self.publication, who) {
                (Some(service), Some(who)) => match tokio::time::timeout(
                    DEADLINE / 2,
                    service.check(&self.directory, &who, packet.payload()),
                )
                .await
                {
                    Ok(Ok(true)) => 1u8,
                    Ok(Ok(false)) => 2,
                    _ => 0,
                },
                _ => 0,
            };
            if let Ok(h) = trace_header::encode(PUBLICATION, trace) {
                tracing::debug!(traceId=%trace.simple(),available=result!=0,"publication lookup");
                let _ = tokio::time::timeout(
                    DEADLINE / 2,
                    reply.respond_with_options(
                        vec![result],
                        msgtrans::SendOptions::new().metadata(h),
                    ),
                )
                .await;
            }
            return;
        }
        let Ok(trace) = trace_header::decode(HEADER, packet.metadata()) else {
            return;
        };
        let Ok(request) = Request::decode(packet.payload()) else {
            return;
        };
        let who = self.peers.lock().unwrap().get(&id).cloned();
        if matches!(request.call, Call::LogicRoutes(_)) {
            self.catalog_links.clear(id);
        }
        let answer = match (who, self.permits.try_acquire()) {
            (None, _) => Answer::Denied,
            (_, Err(_)) => Answer::Busy,
            (Some(who), Ok(_permit)) => {
                let outcome =
                    tokio::time::timeout(DEADLINE / 2, self.dispatch(&who, request)).await;
                let answer = match outcome {
                    Ok(Ok(value)) => value,
                    Ok(Err(err))
                        if err.downcast_ref::<sqlx::Error>().is_some_and(|e| {
                            !matches!(e, sqlx::Error::RowNotFound)
                                && !e
                                    .as_database_error()
                                    .is_some_and(|e| e.is_unique_violation())
                        }) =>
                    {
                        Answer::Busy
                    }
                    Ok(Err(_)) => Answer::Denied,
                    Err(_) => Answer::Busy,
                };
                tracing::debug!(traceId=%trace.simple(),request_id=%request.id.simple(),node=%who.node,
                    accepted=!matches!(answer,Answer::Busy|Answer::Denied),"directory request");
                answer
            }
        };
        if let (Call::LogicRoutes(token), Answer::LogicRoutes(routes)) = (request.call, &answer) {
            if !routes.ids().is_empty() {
                self.catalog_links.bind(id, token);
            }
        }
        if let Ok(frame) = request.reply(answer) {
            let Ok(header) = privchat_internal::trace_header::encode(HEADER, trace) else {
                return;
            };
            let options = msgtrans::SendOptions::new().metadata(header);
            let _ = tokio::time::timeout(DEADLINE / 2, reply.respond_with_options(frame, options))
                .await;
        }
    }
}

/// Keys are SHA-256 fingerprints of verified client leaf certificates in DER.
/// Do not expose this listener on a client-facing port.
pub async fn listener(
    directory: Directory,
    addr: SocketAddr,
    cert: &str,
    key: &str,
    ca: &str,
    allowed: HashMap<[u8; 32], Principal>,
    max_inflight: usize,
) -> Result<TransportServer> {
    listener_with_reads(
        directory,
        addr,
        cert,
        key,
        ca,
        allowed,
        max_inflight,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn listener_with_reads(
    directory: Directory,
    addr: SocketAddr,
    cert: &str,
    key: &str,
    ca: &str,
    allowed: HashMap<[u8; 32], Principal>,
    max_inflight: usize,
    publication: Option<PublicationService>,
    moderation: Option<ModerationService>,
) -> Result<TransportServer> {
    build_listener(
        directory,
        addr,
        cert,
        key,
        ca,
        allowed,
        max_inflight,
        publication,
        moderation,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn build_listener(
    directory: Directory,
    addr: SocketAddr,
    cert: &str,
    key: &str,
    ca: &str,
    allowed: HashMap<[u8; 32], Principal>,
    max_inflight: usize,
    publication: Option<PublicationService>,
    moderation: Option<ModerationService>,
    projection: Option<crate::remote_projection::Service>,
) -> Result<TransportServer> {
    ensure!(
        !allowed.is_empty() && (1..=4096).contains(&max_inflight),
        "invalid directory listener limits"
    );
    let tcp = TcpServerConfig::new(&addr.to_string())?
        .cert_pem(cert)
        .key_pem(key)
        .require_client_ca_pem(ca);
    let catalog_enabled = moderation.as_ref().is_some_and(|s| s.catalog.is_some());
    Ok(TransportServerBuilder::new()
        .protocol(tcp)
        .limits(
            msgtrans::ServerLimits::new()
                .max_payload_size(if projection.is_some() {
                    privchat_internal::directory_link::projection::MAX
                } else if moderation.as_ref().is_some_and(|m| m.planner.is_some()) {
                    // The planner may receive an applied WAL suffix plus the lease envelope.
                    3 * privchat_internal::directory_link::moderation::MAX_COMMIT + 73
                } else if moderation.as_ref().is_some_and(|m| m.commits.is_some()) {
                    privchat_internal::directory_link::moderation::MAX_COMMIT + 73
                } else if moderation.as_ref().is_some_and(|m| m.peer.is_some()) {
                    privchat_internal::directory_link::moderation::MAX_PEER + 73
                } else if moderation.as_ref().is_some_and(|m| m.login_writer.is_some() || m.channels.is_some() || m.invites.is_some() || m.mutations.is_some()) {
                    privchat_internal::directory_link::moderation::MAX_CHANGE + 73
                } else {
                    let base = if publication.as_ref().is_some_and(|p| p.writer.is_some()) {
                        privchat_internal::directory_link::publish::LIMIT
                    } else {
                        160
                    };
                    if moderation.as_ref().is_some_and(|m| m.history.is_some()) {
                        base.max(1024 + 73)
                    } else {
                        base
                    }
                })
                .max_metadata_size(if catalog_enabled { 1024 } else { 64 }),
        )
        .max_connections(allowed.len().saturating_mul(4).max(16))
        .build(Arc::new(Handler {
            catalog_links: catalog::Links::default(),
            catalog_tasks: Arc::new(Semaphore::new(max_inflight.min(16))),
            projection,
            publication,
            moderation: moderation.map(Arc::new),
            lookup_tasks: Arc::new(Semaphore::new(32)),
            directory,
            allowed,
            peers: Mutex::default(),
            permits: Semaphore::new(max_inflight),
        }))
        .await?)
}
