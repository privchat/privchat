//! Logic owns initial membership policy, version allocation and the rollback preview.
use super::*;
#[cfg(feature = "directory-link")]
use bincode::Options;

#[derive(Serialize, Deserialize)]
pub struct GroupIntent {
    owner: u64,
    capacity: u32,
    members: Vec<u64>,
    name: String,
    description: Option<String>,
    qr: String,
}

impl GroupIntent {
    pub fn new(req: InitialGroup<'_>, qr: String) -> Result<Self> {
        let mut members = req.member_ids.to_vec();
        members.push(req.owner);
        members.sort_unstable();
        members.dedup();
        let value = Self {
            owner: req.owner,
            capacity: req.capacity.try_into()?,
            members,
            name: req.name.context("missing group name")?.into(),
            description: req.description.map(str::to_owned),
            qr,
        };
        value.validate()?;
        Ok(value)
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            self.capacity <= i32::MAX as u32
                && self.members.len() <= self.capacity as usize
                && self.members.binary_search(&self.owner).is_ok()
                && self
                    .members
                    .iter()
                    .all(|&id| id > 0 && id <= i64::MAX as u64)
                && self.members.windows(2).all(|w| w[0] < w[1]),
            "invalid group roster"
        );
        ensure!(
            !self.name.trim().is_empty()
                && self.name.chars().count() <= 128
                && !self.name.contains('\0')
                && self.description.as_ref().is_none_or(|s| !s.contains('\0'))
                && self.qr.len() == 16
                && self.qr.bytes().all(|c| c.is_ascii_alphanumeric()),
            "invalid group metadata"
        );
        Ok(())
    }
    async fn stage(&self, tx: &mut Transaction<'_, Postgres>) -> Result<CreateGroup> {
        self.validate()?;

        let command = CreateGroup::plan(
            tx,
            InitialGroup {
                owner: self.owner,
                capacity: self.capacity as usize,
                member_ids: &self.members,
                name: Some(&self.name),
                description: self.description.as_deref(),
            },
            || self.qr.clone(),
        )
        .await?;
        command.persist(tx).await?;
        Ok(command)
    }
    pub async fn commit(&self, pool: &sqlx::PgPool) -> Result<CreateGroup> {
        let mut tx = pool.begin().await?;
        let command = self.stage(&mut tx).await?;
        tx.commit().await?;
        Ok(command)
    }
    pub async fn preview(&self, pool: &sqlx::PgPool) -> Result<CreateGroup> {
        let mut tx = pool.begin().await?;
        let command = self.stage(&mut tx).await?;
        tx.rollback().await?;
        Ok(command)
    }
}

#[cfg(feature = "directory-link")]
impl GroupIntent {
    fn codec(limit: u64) -> impl Options {
        bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_big_endian()
            .with_limit(limit)
            .reject_trailing_bytes()
    }
    fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let mut buf = vec![1];
        Self::codec(65535).serialize_into(&mut buf, self)?;
        Ok(buf)
    }
    fn decode(data: &[u8]) -> Result<Self> {
        ensure!(
            data.first() == Some(&1) && data.len() <= 65536,
            "invalid group plan"
        );
        let req: Self = Self::codec(65535).deserialize(&data[1..])?;
        req.validate()?;
        Ok(req)
    }
    pub(crate) async fn serve(pool: &sqlx::PgPool, data: &[u8]) -> Result<Vec<u8>> {
        let cmd = Self::decode(data)?.preview(pool).await?;
        let mut response = vec![1];
        Self::codec(262143).serialize_into(&mut response, &cmd)?;
        Ok(response)
    }
    pub(crate) async fn write_reply(
        tx: &mut Transaction<'_, Postgres>,
        data: &[u8],
    ) -> Result<Vec<u8>> {
        let cmd = Self::decode(data)?.stage(tx).await?;
        let mut response = vec![2];
        Self::codec(262143).serialize_into(&mut response, &cmd)?;
        Ok(response)
    }
    pub async fn commit_remote(
        &self,
        remote: &privchat_internal::directory_link::moderation::Remote<'_>,
    ) -> Result<CreateGroup> {
        let grant = remote.view.projection_grant()?;
        let reply = remote.commit_group(&self.encode()?).await?;
        ensure!(
            remote.view.locally_ready() && remote.view.projection_grant()? == grant,
            "group writer lease changed"
        );
        self.accept_kind(&reply, 2)
    }
    fn accept(&self, data: &[u8]) -> Result<CreateGroup> {
        self.accept_kind(data, 1)
    }
    fn accept_kind(&self, data: &[u8], kind: u8) -> Result<CreateGroup> {
        ensure!(
            data.first() == Some(&kind) && data.len() <= 262144,
            "invalid group plan reply"
        );
        let cmd: CreateGroup = Self::codec(262143).deserialize(&data[1..])?;
        cmd.validate()?;
        ensure!(
            cmd.owner as u64 == self.owner
                && cmd.capacity as u32 == self.capacity
                && cmd.name == self.name
                && cmd.description == self.description
                && cmd.qr == self.qr
                && cmd
                    .members
                    .iter()
                    .map(|&n| n as u64)
                    .eq(self.members.iter().copied()),
            "group plan mismatch"
        );
        Ok(cmd)
    }
    pub async fn remote(
        &self,
        remote: &privchat_internal::directory_link::moderation::Remote<'_>,
    ) -> Result<CreateGroup> {
        let reply = remote.create_group(&self.encode()?).await?;
        self.accept(&reply)
    }
}

#[cfg(all(test, feature = "directory-link"))]
#[test]
fn moderation_group_plan_binds_all_fields_and_rejects_partial_frames() -> Result<()> {
    let req = GroupIntent::new(
        InitialGroup {
            owner: 2,
            capacity: 2,
            member_ids: &[3, 2, 3],
            name: Some("group"),
            description: None,
        },
        "a".repeat(16),
    )?;
    assert_eq!(req.members, [2, 3]);
    let mut data = req.encode()?;
    for n in 0..data.len() {
        assert!(GroupIntent::decode(&data[..n]).is_err());
    }
    GroupIntent::decode(&data)?;
    data.push(0);
    assert!(GroupIntent::decode(&data).is_err());
    let mut cmd = Planned(record::CreateGroup {
        channel: 9,
        owner: 2,
        capacity: 2,
        members: vec![2, 3],
        name: "group".into(),
        description: None,
        qr: "a".repeat(16),
        created: 1,
        group_version: 1,
        channel_version: 1,
        member_versions: vec![1, 2],
        user_versions: vec![2, 3],
    });
    let wire = |cmd: &CreateGroup| {
        let mut data = vec![1];
        GroupIntent::codec(262143)
            .serialize_into(&mut data, cmd)
            .unwrap();
        data
    };
    let mut data = wire(&cmd);
    req.accept(&data)?;
    assert!(req.accept_kind(&data, 2).is_err());
    data[0] = 2;
    req.accept_kind(&data, 2)?;
    assert!(req.accept(&data).is_err());
    data[0] = 1;
    for n in 0..data.len() {
        assert!(req.accept(&data[..n]).is_err());
    }
    data.push(0);
    assert!(req.accept(&data).is_err());
    cmd.0.members[1] = 4;
    assert!(req.accept(&wire(&cmd)).is_err());
    cmd.0.members[1] = 3;
    cmd.0.member_versions[1] = 1;
    assert!(req.accept(&wire(&cmd)).is_err());
    Ok(())
}
