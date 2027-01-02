use super::*;
use privchat_internal::directory_link::admissions::permit::{Accepted, Action, Reply, Request};
use privchat_protocol::{MediaRef, MediaRole};

impl Owner {
    async fn registered(self, pool: &PgPool, id: Uuid) -> Result<Ticket> {
        let mut conn = pool.acquire().await?;
        self.check_generation(&mut conn).await?;
        let db = database(&mut conn).await?;
        let gid: String = sqlx::query_scalar(
            "SELECT gid FROM public.privchat_raft_admission_requests
            WHERE request_id=$1 AND role_name=current_user",
        )
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
        self.parse_ticket(db, &gid)
    }

    pub(crate) async fn permit(self, pool: &PgPool, q: &Request) -> Result<Reply> {
        ensure!(self.term == q.term, "wrong permit term");
        match &q.action {
            Action::Prepare {
                digest,
                channel,
                rows,
            } => {
                q.validate()?;
                let service = match rows[0].identity {
                    Sender::Device(..) => None,
                    identity => Some(identity),
                };
                // Admission only needs file ownership, not presentation roles.
                let files: Vec<Vec<_>> = rows
                    .iter()
                    .map(|r| {
                        r.files
                            .iter()
                            .map(|id| MediaRef {
                                file_id: *id as u64,
                                role: MediaRole::Original,
                                ordinal: 0,
                            })
                            .collect()
                    })
                    .collect();
                let sends = rows
                    .iter()
                    .zip(&files)
                    .map(|(row, attachments)| Send {
                        channel: *channel,
                        sender: row.sender as u64,
                        message: row.message as u64,
                        expected_type: Some(row.kind),
                        pending_head: row.pending_head,
                        device: match row.identity {
                            Sender::Device(id, version) => Some((id, version)),
                            _ => None,
                        },
                        attachments,
                    })
                    .collect();
                let attempt = Attempt {
                    request_id: q.id,
                    content_digest: *digest,
                };
                let mut preparing = false;
                let outcome = self
                    .prepare_sender(pool, attempt, sends, service, async {
                        preparing = true;
                        Ok(())
                    })
                    .await;
                let outcome = match outcome {
                    Ok(value) => value,
                    Err(e) if e.is::<SenderDenied>() => return Ok(Reply::SenderDenied),
                    Err(e) if !preparing || e.is::<NotPrepared>() => {
                        tracing::warn!(error=%e, "device permit unavailable before durable admission");
                        return Ok(Reply::Unavailable);
                    }
                    Err(e) => return Err(e),
                };
                Ok(match outcome {
                    Outcome::Reconcile(_) => Reply::Reconcile,
                    Outcome::Rejected(i, d) => match d {
                        Decision::StaleDevice => Reply::Stale(i.try_into()?),
                        Decision::Denied { membership_version } => {
                            Reply::Denied(i.try_into()?, membership_version)
                        }
                        Decision::InvalidAttachment(id) => {
                            Reply::InvalidFile(i.try_into()?, id.try_into()?)
                        }
                        _ => anyhow::bail!("unexpected admission refusal"),
                    },
                    Outcome::Prepared(_, decisions) => {
                        let mut accepted = Vec::with_capacity(decisions.len());
                        for d in decisions {
                            let Decision::Accepted {
                                channel_type,
                                membership_version,
                                recipients,
                            } = d
                            else {
                                anyhow::bail!("partial authorization")
                            };
                            accepted.push(Accepted {
                                kind: channel_type,
                                version: membership_version,
                                recipients,
                            });
                        }
                        Reply::Prepared(accepted)
                    }
                })
            }
            Action::Bind(claim) => {
                let ticket = self.registered(pool, q.id).await?;
                Ok(match self.bind_payloads(pool, ticket, claim).await? {
                    Binding::First => Reply::Bound,
                    Binding::Replay => Reply::Reconcile,
                })
            }
            Action::Applied(_) | Action::NotSubmitted(_) | Action::Cancel => {
                let ticket = self.registered(pool, q.id).await?;
                let claim = if let Action::Applied(c) | Action::NotSubmitted(c) = &q.action {
                    Some(c)
                } else {
                    None
                };
                self.release_resolved(pool, ticket, claim).await?;
                Ok(Reply::Released)
            }
        }
    }
}
