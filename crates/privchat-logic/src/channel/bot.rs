//! A subscription never commits independently of its required Direct rows.
use super::{CreateDirect, DirectPlan, Planned};
use anyhow::{ensure, Context, Result};
use bincode::Options;
use privchat_internal::channel_record::{BotDirect, BotFollow};
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub user: i64,
    pub bot: i64,
    pub follow: bool,
}

#[derive(Serialize, Deserialize)]
pub enum Outcome {
    Missing,
    NotBot,
    Disabled,
    NotFollowing,
    Already { channel: i64, at: i64 },
    Apply(BotFollow),
}

fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(4096)
        .reject_trailing_bytes()
}

impl Request {
    fn check(self) -> Result<()> {
        ensure!(
            self.user > 0 && self.bot > 0 && self.user != self.bot,
            "invalid bot pair"
        );
        Ok(())
    }
    fn accept(self, r: &Outcome) -> Result<()> {
        match r {
            Outcome::Apply(c) => {
                c.validate()?;
                ensure!(
                    (c.user, c.bot, c.follow) == (self.user, self.bot, self.follow),
                    "wrong bot command"
                );
            }
            Outcome::Already { channel, at } => ensure!(
                self.follow && *channel > 0 && *at > 0,
                "invalid bot receipt"
            ),
            Outcome::NotFollowing => ensure!(!self.follow, "wrong bot result"),
            _ => ensure!(self.follow, "unexpected follow refusal"),
        }
        Ok(())
    }

    async fn execute(self, tx: &mut Transaction<'_, Postgres>) -> Result<Outcome> {
        self.check()?;
        let (user, bot) = (self.user, self.bot);
        let (left, right) = (user.min(bot), user.max(bot));
        super::standalone_direct::lock_pair(tx, left, right).await?;
        if self.follow {
            let accounts = sqlx::query_as::<_, (i64, i16, i16)>(
                "SELECT user_id,COALESCE(user_type,0)::smallint,COALESCE(status,0)::smallint
                 FROM privchat_users WHERE user_id IN ($1,$2) ORDER BY user_id FOR SHARE",
            )
            .bind(left)
            .bind(right)
            .fetch_all(&mut **tx)
            .await?;
            let Some((_, kind, status)) = accounts.iter().find(|row| row.0 == bot) else {
                return Ok(Outcome::Missing);
            };
            if *kind != 2 {
                return Ok(Outcome::NotBot);
            }
            if *status != 0 {
                return Ok(Outcome::Disabled);
            }
            ensure!(
                accounts.len() == 2 && accounts.iter().all(|a| a.1 != 3),
                "invalid bot follower"
            );
        }
        let old=sqlx::query_as::<_,(i64,i16,i64)>(
            "SELECT id,status,channel_id FROM privchat_bot_follow WHERE user_id=$1 AND bot_user_id=$2 FOR UPDATE")
            .bind(user).bind(bot).fetch_optional(&mut **tx).await?;
        let at = chrono::Utc::now().timestamp_millis();
        let (channel, direct) = if self.follow {
            match CreateDirect::plan(tx, left, right, Some("bot_follow"), None).await? {
                DirectPlan::New(d) => (d.channel, BotDirect::New(d.0)),
                DirectPlan::Repair(d) => (d.channel, BotDirect::Repair(d.0)),
                DirectPlan::Existing(id) => {
                    let channel = i64::try_from(id)?;
                    if matches!(old,Some((_,1,c)) if c==channel) {
                        return Ok(Outcome::Already { channel, at });
                    }
                    (channel, BotDirect::Existing)
                }
            }
        } else {
            let Some((_, 1, channel)) = old else {
                return Ok(Outcome::NotFollowing);
            };
            (channel, BotDirect::Existing)
        };
        let id = match old {
            Some((id, ..)) => id,
            None => {
                sqlx::query_scalar("SELECT nextval('privchat_bot_follow_id_seq')")
                    .fetch_one(&mut **tx)
                    .await?
            }
        };
        let change = BotFollow {
            user,
            bot,
            channel,
            id,
            at,
            follow: self.follow,
            previous: old.map(|(_, s, c)| (s, c)),
            direct,
        };
        persist(&change, tx).await?;
        Ok(Outcome::Apply(change))
    }
}

pub(crate) async fn persist(c: &BotFollow, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    c.validate()?;
    match &c.direct {
        BotDirect::New(d) => Planned(d.clone()).persist(tx).await?,
        BotDirect::Repair(d) => Planned(d.clone()).persist(tx).await?,
        BotDirect::Existing if c.follow => {
            sqlx::query("SELECT 1 FROM privchat_channels WHERE channel_id=$1 AND channel_type=0
                AND LEAST(direct_user1_id,direct_user2_id)=$2 AND GREATEST(direct_user1_id,direct_user2_id)=$3 FOR SHARE")
                .bind(c.channel).bind(c.user.min(c.bot)).bind(c.user.max(c.bot)).fetch_one(&mut **tx).await.context("bot Direct changed")?;
        }
        _ => {}
    }
    let result = if let Some((status, channel)) = c.previous {
        sqlx::query(
            "UPDATE privchat_bot_follow SET status=$6,channel_id=$7,
            followed_at=CASE WHEN $6=1 AND status=0 THEN $8 ELSE followed_at END,
            unfollowed_at=CASE WHEN $6=0 THEN $8 ELSE NULL END,updated_at=$8
            WHERE id=$1 AND user_id=$2 AND bot_user_id=$3 AND status=$4 AND channel_id=$5",
        )
        .bind(c.id)
        .bind(c.user)
        .bind(c.bot)
        .bind(status)
        .bind(channel)
        .bind(i16::from(c.follow))
        .bind(c.channel)
        .bind(c.at)
        .execute(&mut **tx)
        .await?
    } else {
        sqlx::query("INSERT INTO privchat_bot_follow(id,user_id,bot_user_id,channel_id,status,followed_at,created_at,updated_at)
            VALUES($1,$2,$3,$4,1,$5,$5,$5)")
            .bind(c.id).bind(c.user).bind(c.bot).bind(c.channel).bind(c.at).execute(&mut **tx).await?
    };
    ensure!(result.rows_affected() == 1, "bot predecessor diverged");
    Ok(())
}

async fn run(
    tx: &mut Transaction<'_, Postgres>,
    q: Request,
    plan: bool,
) -> Result<(Outcome, Vec<u8>)> {
    let outcome = q.execute(tx).await?;
    q.accept(&outcome)?;
    let bytes = codec().serialize(&(q, plan, &outcome))?;
    Ok((outcome, bytes))
}
#[cfg(feature = "directory-link")]
pub(crate) async fn serve(
    tx: &mut Transaction<'_, Postgres>,
    data: &[u8],
    plan: bool,
) -> Result<Vec<u8>> {
    Ok(run(tx, codec().deserialize(data)?, plan).await?.1)
}
#[cfg(feature = "directory-link")]
pub(crate) async fn preview(pool: &sqlx::PgPool, data: &[u8]) -> Result<Vec<u8>> {
    let mut tx = pool.begin().await?;
    let bytes = serve(&mut tx, data, true).await?;
    tx.rollback().await?;
    Ok(bytes)
}
impl super::entities::Reads<'_> {
    pub async fn bot_follow(&self, q: Request, plan: bool) -> Result<Outcome> {
        q.check()?;
        #[cfg(feature = "directory-link")]
        if let Some(link) = &self.remote {
            let grant = if plan {
                None
            } else {
                Some(link.view.projection_grant()?)
            };
            let bytes = link.bot_follow(&codec().serialize(&q)?, plan).await?;
            let (echo, mode, outcome): (Request, bool, Outcome) = codec().deserialize(&bytes)?;
            ensure!(echo == q && mode == plan, "bot response mismatch");
            q.accept(&outcome)?;
            if let Some(grant) = grant {
                ensure!(
                    link.view.locally_ready() && grant == link.view.projection_grant()?,
                    "bot writer changed"
                );
            }
            return Ok(outcome);
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        let outcome = run(&mut tx, q, plan).await?.0;
        if plan {
            tx.rollback().await?
        } else {
            tx.commit().await?
        }
        Ok(outcome)
    }
}
