use super::*;
use privchat_logic::channel::snapshot;

impl ChannelService {
    pub(crate) async fn recipient_ids(&self, channel: u64) -> Result<Vec<u64>> {
        let id = i64::try_from(channel).map_err(|_| ServerError::Validation("invalid channel ID".into()))?;
        let reads = self.entity_reads();
        let value = match &reads.remote {
            Some(link) => snapshot::remote_recipients(link, id).await,
            None => snapshot::recipients(reads.pool, id).await,
        }.map_err(|e| ServerError::Database(format!("channel recipients: {e}")))?;
        value.map(|(_,ids)|ids).ok_or_else(||ServerError::NotFound(format!("Channel not found: {channel}")))
    }

    /// Point check only. Never cache a partial roster. Logic rechecks inside search.
    pub(crate) async fn history_visible(&self, channel: u64, viewer: u64) -> Result<bool> {
        Ok(self.scoped_snapshot(channel, Some(viewer)).await?
            .is_some_and(|(ch, _)| ch.is_member(viewer)))
    }

    pub(crate) async fn regional_snapshot(
        &self,
        channel_id: u64,
    ) -> Result<Option<Channel>> {
        Ok(self.scoped_snapshot(channel_id, None).await?.map(|v| v.0))
    }

    pub(super) async fn scoped_snapshot(
        &self,
        channel_id: u64,
        sender: Option<u64>,
    ) -> Result<Option<(Channel, Option<snapshot::Posting>)>> {
        let unavailable = || ServerError::ServiceUnavailable("channel snapshot unavailable".into());
        let id = i64::try_from(channel_id).map_err(|_| unavailable())?;
        let uid = sender
            .map(i64::try_from)
            .transpose()
            .map_err(|_| unavailable())?;
        let read = if let Some(view) = self.moderation.get().or_else(|| self.channel_writer.get()) {
            let remote = privchat_internal::directory_link::moderation::Remote {
                view,
                trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
            };
            snapshot::remote(&remote, id, uid).await
        } else {
            snapshot::load(self.pool(), id, uid).await
        };
        let Some(value) = read.map_err(|e| {
            warn!(channel_id,error=%e,"regional channel snapshot unavailable");
            unavailable()
        })?
        else {
            return Ok(None);
        };
        let h = value.head;
        let mut channel = Channel::from_db_row(
            h.channel_id,
            h.channel_type,
            h.direct_user1_id,
            h.direct_user2_id,
            h.group_id,
            h.last_message_id,
            h.last_message_at,
            h.message_count,
            h.created_at,
            h.updated_at,
            h.sync_version,
        );
        if let Some(policy) = value.policy {
            channel.creator_id = policy.owner_id as u64;
            channel.metadata.name = Some(policy.name);
            channel.metadata.description = policy.description;
            channel.metadata.avatar_url = policy.avatar_url;
            channel.metadata.announcement = policy.announcement;
            channel.metadata.max_members = policy.max_members.and_then(|n| usize::try_from(n).ok());
            let settings = channel
                .settings
                .get_or_insert_with(crate::model::channel::ChannelSettings::default);
            settings.max_members = policy.max_members.and_then(|n| u32::try_from(n).ok());
            settings.is_muted = policy.all_muted;
            settings.allow_search = policy.allow_search;
            settings.join_policy = policy.join_policy as u8;
            settings.require_approval = policy.join_policy == 1;
            settings.allow_member_invite = policy.allow_member_invite;
            settings.allow_member_add_friend = policy.allow_member_add_friend;
        }
        for m in value.members {
            let permissions = serde_json::from_str(&m.permissions).map_err(|_| unavailable())?;
            let member = crate::model::ChannelParticipant::from_db_row(
                id,
                m.user_id,
                m.role,
                m.nickname,
                permissions,
                m.mute_until,
                m.joined_at,
                None,
            )
            .to_channel_member();
            channel.members.insert(member.user_id, member);
        }
        if sender.is_none() {
            self.channels
                .write()
                .await
                .insert(channel_id, channel.clone());
        }
        Ok(Some((channel, value.posting)))
    }
}

impl ChannelService {
    pub(super) async fn regional_list(&self, user_id: u64) -> Result<Vec<(Channel, u8)>> {
        use futures::{stream, StreamExt, TryStreamExt};
        use privchat_logic::channel::index;
        let unavailable = || ServerError::ServiceUnavailable("channel index unavailable".into());
        let user = i64::try_from(user_id).map_err(|_| unavailable())?;
        let mut after = 0;
        let mut items = Vec::new();
        loop {
            let page = if let Some(view) = self.moderation.get().or_else(|| self.channel_writer.get()) {
                let remote = privchat_internal::directory_link::moderation::Remote {
                    view,
                    trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
                };
                index::remote(&remote, user, after).await
            } else {
                index::load(self.pool(), user, after).await
            }
            .map_err(|e| {
                warn!(user_id,error=%e,"channel index unavailable");
                unavailable()
            })?;
            let more = page.len() == index::PAGE;
            if let Some(last) = page.last() {
                after = last.0;
            }
            let mut reads = stream::iter(page)
                .map(|(id, flags)| async move {
                    self.regional_snapshot(id as u64)
                        .await
                        .map(|c| (c, flags))
                })
                .buffered(4);
            while let Some((channel, flags)) = reads.try_next().await? {
                if let Some(ch) =
                    channel.filter(|c| c.is_active() && c.members.contains_key(&user_id))
                {
                    items.push((ch, flags));
                }
            }
            if !more {
                return Ok(items);
            }
        }
    }
}
