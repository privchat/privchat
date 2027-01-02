//! Room policies and monotone revocations are authoritative in PostgreSQL.
use anyhow::{ensure, Result};
#[cfg(feature = "directory-link")]
use bincode::Options;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;

const BATCH: usize = 256;
#[derive(Serialize, Deserialize, Debug)]
enum Action {
    Policy,
    Cutoffs(Vec<(i64, String)>),
    Register(bool, i64),
    Revoke(i64, String, i64),
}
#[derive(Serialize, Deserialize, Debug)]
enum Value {
    Required(bool),
    Cutoffs(Vec<Option<i64>>),
    Registered,
    Revoked(i64),
}
#[derive(Serialize, Deserialize)]
struct Request {
    channel: i64,
    action: Action,
}
#[derive(Serialize, Deserialize)]
struct Reply {
    method: u8,
    channel: i64,
    value: Value,
}

impl Request {
    fn write(&self) -> bool {
        matches!(self.action, Action::Register(..) | Action::Revoke(..))
    }
    fn method(&self, regional: bool) -> u8 {
        111 + 2 * u8::from(self.write()) + u8::from(regional)
    }
    fn check(&self) -> Result<()> {
        let valid = |id: i64, device: &str| id > 0 && device.len() <= 512 && !device.contains('\0');
        ensure!(
            self.channel > 0
                && match &self.action {
                    Action::Policy => true,
                    Action::Register(_, at) => *at >= 0,
                    Action::Cutoffs(pairs) =>
                        (1..=BATCH).contains(&pairs.len())
                            && pairs.iter().all(|(u, d)| valid(*u, d)),
                    Action::Revoke(u, d, at) => valid(*u, d) && *at >= 0,
                },
            "invalid Room request"
        );
        Ok(())
    }
    fn verify(&self, reply: Reply, method: u8) -> Result<Value> {
        ensure!(
            reply.method == method
                && reply.channel == self.channel
                && match (&self.action, &reply.value) {
                    (Action::Policy, Value::Required(_))
                    | (Action::Register(..), Value::Registered) => true,
                    (Action::Cutoffs(pairs), Value::Cutoffs(times)) =>
                        pairs.len() == times.len() && times.iter().flatten().all(|v| *v >= 0),
                    (Action::Revoke(_, _, at), Value::Revoked(cutoff)) => cutoff >= at,
                    _ => false,
                },
            "invalid Room reply"
        );
        Ok(reply.value)
    }
    async fn run(&self, conn: &mut PgConnection) -> Result<Value> {
        let channel = self.channel;
        Ok(match &self.action{
            Action::Policy=>Value::Required(sqlx::query_scalar("SELECT ticket_required FROM public.privchat_room_policies WHERE channel_id=$1")
                .bind(channel).fetch_optional(conn).await?.unwrap_or(false)),
            Action::Register(required,at)=>{
                sqlx::query("INSERT INTO public.privchat_room_policies(channel_id,ticket_required,created_at)
                    VALUES ($1,$2,$3) ON CONFLICT(channel_id) DO NOTHING")
                    .bind(channel).bind(required).bind(at).execute(conn).await?;
                Value::Registered
            }
            Action::Revoke(user,device,at)=>Value::Revoked(sqlx::query_scalar(
                "INSERT INTO public.privchat_room_access_revocations AS r(channel_id,user_id,device_id,revoked_at)
                 VALUES($1,$2,$3,$4) ON CONFLICT(channel_id,user_id,device_id)
                 DO UPDATE SET revoked_at=GREATEST(r.revoked_at,EXCLUDED.revoked_at) RETURNING revoked_at")
                .bind(channel).bind(user).bind(device).bind(at).fetch_one(conn).await?),
            Action::Cutoffs(pairs)=>{
                let (users,devices):(Vec<i64>,Vec<&str>)=pairs.iter().map(|(u,d)|(*u,d.as_str())).unzip();
                let times=sqlx::query_scalar("SELECT GREATEST(u.revoked_at,d.revoked_at)
                    FROM unnest($2::bigint[], $3::text[]) WITH ORDINALITY AS q(uid,device,ord)
                    LEFT JOIN public.privchat_room_access_revocations u
                        ON u.channel_id=$1 AND u.user_id=q.uid AND u.device_id=''
                    LEFT JOIN public.privchat_room_access_revocations d
                        ON d.channel_id=$1 AND d.user_id=q.uid AND d.device_id=q.device
                    ORDER BY q.ord")
                    .bind(channel).bind(users).bind(devices).fetch_all(conn).await?;
                Value::Cutoffs(times)
            }
        })
    }
}

#[cfg(feature = "directory-link")]
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(262144)
        .reject_trailing_bytes()
}
#[cfg(feature = "directory-link")]
pub(crate) async fn serve(conn: &mut PgConnection, data: &[u8], method: u8) -> Result<Vec<u8>> {
    let q: Request = codec().deserialize(data)?;
    q.check()?;
    ensure!(
        method == q.method(method == 112 || method == 114),
        "wrong Room method"
    );
    let value = q.run(conn).await?;
    Ok(codec().serialize(&Reply {
        method,
        channel: q.channel,
        value,
    })?)
}

impl super::entities::Reads<'_> {
    async fn room(&self, channel: i64, action: Action, regional: bool) -> Result<Value> {
        let q = Request { channel, action };
        q.check()?;
        let method = q.method(regional);
        #[cfg(feature = "directory-link")]
        if let Some(remote) = &self.remote {
            let data = remote.room(&codec().serialize(&q)?, method).await?;
            return q.verify(codec().deserialize(&data)?, method);
        }
        ensure!(!regional, "missing regional Room service");
        let mut conn = self.pool.acquire().await?;
        let value = q.run(&mut conn).await?;
        q.verify(
            Reply {
                method,
                channel,
                value,
            },
            method,
        )
    }
    pub async fn room_policy(&self, channel: i64, regional: bool) -> Result<bool> {
        let Value::Required(v) = self.room(channel, Action::Policy, regional).await? else {
            anyhow::bail!("invalid Room policy")
        };
        Ok(v)
    }
    pub async fn register_room(
        &self,
        channel: i64,
        required: bool,
        at: i64,
        regional: bool,
    ) -> Result<()> {
        self.room(channel, Action::Register(required, at), regional)
            .await?;
        Ok(())
    }
    pub async fn revoke_room(
        &self,
        channel: i64,
        user: i64,
        device: &str,
        at: i64,
        regional: bool,
    ) -> Result<i64> {
        let Value::Revoked(v) = self
            .room(channel, Action::Revoke(user, device.into(), at), regional)
            .await?
        else {
            anyhow::bail!("invalid Room revocation")
        };
        Ok(v)
    }
    pub async fn room_cutoffs(
        &self,
        channel: i64,
        pairs: &[(i64, String)],
        regional: bool,
    ) -> Result<Vec<Option<i64>>> {
        let mut out = Vec::with_capacity(pairs.len());
        for chunk in pairs.chunks(BATCH) {
            let Value::Cutoffs(v) = self
                .room(channel, Action::Cutoffs(chunk.to_vec()), regional)
                .await?
            else {
                anyhow::bail!("invalid Room batch")
            };
            out.extend(v);
        }
        Ok(out)
    }
}
