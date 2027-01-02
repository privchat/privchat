//! HTTP projections of Logic catalog results.
use super::{regional, ChannelService, Result, ServerError};
use privchat_logic::channel::catalog::{Query, Reply};
use serde_json::{json, Value};

fn id(value: u64) -> Result<i64> {
    i64::try_from(value)
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| ServerError::Validation("invalid catalog ID".into()))
}

impl ChannelService {
    async fn catalog(&self, q: Query) -> Result<Reply> {
        self.entity_reads()
            .catalog(q, regional::enabled())
            .await
            .map_err(|e| ServerError::Database(format!("channel catalog: {e}")))
    }

    async fn channel_page(&self, q: Query) -> Result<(Vec<Value>, u32)> {
        let Reply::Channels(rows, total) = self.catalog(q).await? else {
            return Err(ServerError::Database("invalid catalog page".into()));
        };
        let items = rows.into_iter().map(|r| {
            let mut value = json!({
                "channel_id":r.channel_id,"group_id":r.group_id,"name":r.name,
                "description":r.description,"member_count":r.member_count,"message_count":r.message_count,
                "created_at":r.created_at,"updated_at":r.updated_at,
            });
            if matches!(q, Query::Groups(..) | Query::Group(_)) {
                value["owner_id"] = json!(r.owner_id);
                if matches!(q, Query::Group(_)) {
                    value["owner_username"] = json!(r.owner_username);
                    value["owner_display_name"] = json!(r.owner_display_name);
                    value["owner_avatar_url"] = json!(r.owner_avatar_url);
                }
            } else {
                value["channel_type"] = json!(r.channel_type);
                value["name"] = json!(r.name.unwrap_or_default());
            }
            if matches!(q, Query::Channels(..)) {
                value["last_message"] = r.last_message_id.map_or(Value::Null, |mid| {
                    json!({"message_id":mid,"timestamp":r.last_message_at})
                });
            } else {
                value["last_message_id"] = json!(r.last_message_id);
                value["last_message_at"] = json!(r.last_message_at);
            }
            value
        }).collect();
        Ok((items, total))
    }

    pub async fn list_groups_admin(&self, page: u32, page_size: u32) -> Result<(Vec<Value>, u32)> {
        self.channel_page(Query::Groups(page.max(1), page_size.clamp(1, 100)))
            .await
    }
    pub async fn get_group_admin(&self, group_id: u64) -> Result<Value> {
        self.channel_page(Query::Group(id(group_id)?))
            .await?
            .0
            .pop()
            .ok_or_else(|| ServerError::NotFound(format!("群组 {} 不存在", group_id)))
    }
    pub async fn list_channels_admin(
        &self,
        page: u32,
        page_size: u32,
        channel_type: Option<i16>,
        user_id: Option<u64>,
    ) -> Result<(Vec<Value>, u32)> {
        self.channel_page(Query::Channels(
            page.max(1),
            page_size.clamp(1, 100),
            channel_type,
            user_id.map(id).transpose()?,
        ))
        .await
    }
    pub async fn get_channel_admin(&self, channel_id: u64) -> Result<Option<Value>> {
        Ok(self
            .channel_page(Query::Channel(id(channel_id)?))
            .await?
            .0
            .pop())
    }
    async fn member_page(&self, q: Query) -> Result<(Vec<Value>, u32)> {
        let Reply::Members(rows, total) = self.catalog(q).await? else {
            return Err(ServerError::Database("invalid member page".into()));
        };
        let items = rows.into_iter().map(|r| {
            let mut value = json!({"user_id":r.user_id,"role":r.role,"joined_at":r.joined_at,"nickname":r.nickname});
            if matches!(q, Query::Members(..)) {
                value["username"] = json!(r.username);
                value["display_name"] = json!(r.display_name);
                value["avatar_url"] = json!(r.avatar_url);
            }
            value
        }).collect();
        Ok((items, total))
    }
    pub async fn list_members_admin(
        &self,
        group_id: u64,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<Value>, u32)> {
        self.member_page(Query::Members(
            id(group_id)?,
            page.max(1),
            page_size.clamp(1, 200),
        ))
        .await
    }
    pub async fn list_participants_admin(
        &self,
        channel_id: u64,
        page: u32,
        page_size: u32,
    ) -> Result<(Vec<Value>, u32)> {
        self.member_page(Query::Participants(
            id(channel_id)?,
            page.max(1),
            page_size.clamp(1, 100),
        ))
        .await
    }
    pub async fn get_user_groups_admin(&self, user_id: u64) -> Result<Vec<Value>> {
        let Reply::UserGroups(rows) = self.catalog(Query::UserGroups(id(user_id)?)).await? else {
            return Err(ServerError::Database("invalid group list".into()));
        };
        Ok(rows.into_iter().map(|r| json!(r)).collect())
    }
    pub async fn get_group_stats_admin(&self) -> Result<Value> {
        let Reply::Stats(total, active, dissolved) = self.catalog(Query::Stats).await? else {
            return Err(ServerError::Database("invalid group stats".into()));
        };
        Ok(json!({"total":total,"active":active,"dissolved":dissolved}))
    }
}
