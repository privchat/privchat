//! Full policy access for embedded callers. Regional writes use ordered changes.
use sqlx::PgPool;

#[derive(sqlx::FromRow)]
pub struct Fields {
    pub allow_search: bool,
    pub join_policy: i16,
    pub allow_member_invite: bool,
    pub allow_member_add_friend: bool,
    pub all_muted: bool,
    pub allow_member_post: bool,
    pub forbid_forward: bool,
}

pub async fn load(pool: &PgPool, group_id: i64) -> sqlx::Result<Option<Fields>> {
    sqlx::query_as::<_, Fields>(
            "SELECT allow_search, join_policy, allow_member_invite, allow_member_add_friend, all_muted, allow_member_post, forbid_forward \
             FROM privchat_groups WHERE group_id = $1",
        )
        .bind(group_id)
        .fetch_optional(pool)
        .await
}

pub struct Patch {
    pub allow_search: Option<bool>,
    pub join_policy: Option<i16>,
    pub allow_member_invite: Option<bool>,
    pub allow_member_add_friend: Option<bool>,
    pub all_muted: Option<bool>,
    pub allow_member_post: Option<bool>,
    pub forbid_forward: Option<bool>,
}

pub async fn update(
    pool: &PgPool,
    group_id: i64,
    patch: Patch,
    updated_at: i64,
) -> sqlx::Result<()> {
    let Patch {
        allow_search,
        join_policy,
        allow_member_invite,
        allow_member_add_friend,
        all_muted,
        allow_member_post,
        forbid_forward,
    } = patch;
    sqlx::query(
        "UPDATE privchat_groups SET \
             allow_search = COALESCE($2, allow_search), \
             join_policy = COALESCE($3, join_policy), \
             allow_member_invite = COALESCE($4, allow_member_invite), \
             allow_member_add_friend = COALESCE($5, allow_member_add_friend), \
             all_muted = COALESCE($6, all_muted), \
             allow_member_post = COALESCE($7, allow_member_post), \
             forbid_forward = COALESCE($8, forbid_forward), \
             updated_at = $9 \
             WHERE group_id = $1",
    )
    .bind(group_id)
    .bind(allow_search)
    .bind(join_policy)
    .bind(allow_member_invite)
    .bind(allow_member_add_friend)
    .bind(all_muted)
    .bind(allow_member_post)
    .bind(forbid_forward)
    .bind(updated_at)
    .execute(pool)
    .await?;
    Ok(())
}
