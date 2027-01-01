//! Control-plane inputs are authenticated by the caller. No per-request allocation.
use super::{lookup, Destination, Error, Method, Service, Table, REQUEST_COUNT};

fn validate(digest: &str, ids: &[u16], role: Option<Service>) -> Result<(), Error> {
    Table::pin(digest)?;
    if ids.len() > REQUEST_COUNT || ids.windows(2).any(|w| w[0] >= w[1]) {
        return Err(Error::Metadata);
    }
    for &id in ids {
        let method = lookup(id).ok_or(Error::Unknown)?;
        if role.is_some_and(|r| r != method.service()) {
            return Err(Error::Mismatch);
        }
    }
    Ok(())
}

/// Created once per endpoint generation, never from client-supplied role claims.
#[derive(Clone, Debug)]
pub struct Publication {
    role: Service,
    ids: Box<[u16]>,
}

impl Publication {
    pub fn role(&self) -> Service {
        self.role
    }
    pub fn local(role: Service, bound: &[Method], allow: &[Method]) -> Self {
        let mut ids: Vec<_> = bound
            .iter()
            .filter(|m| m.protocol() && m.service() == role && allow.contains(m))
            .map(|m| m.id())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        Self {
            role,
            ids: ids.into(),
        }
    }

    pub fn peer(role: Service, digest: &str, ids: &[u16]) -> Result<Self, Error> {
        validate(digest, ids, Some(role))?;
        Ok(Self {
            role,
            ids: ids.into(),
        })
    }

    pub fn ids(&self) -> &[u16] {
        &self.ids
    }

    /// Use the live local publication, even if the Gate negotiated an older set.
    pub fn check_rpc(&self, id: u16, path: &str) -> Result<(), Error> {
        if self.ids.binary_search(&id).is_err() {
            return Err(Error::Unpublished);
        }
        Table(()).check_rpc(self.role, id, path)
    }
}

#[derive(Debug)]
pub struct SessionRoutes(Box<[u16]>);

impl SessionRoutes {
    pub fn negotiate(
        digest: &str,
        client: &[u16],
        allow: &[Method],
        logic: &Publication,
        msg: &Publication,
    ) -> Result<Self, Error> {
        validate(digest, client, None)?;
        if logic.role != Service::Logic || msg.role != Service::Msg {
            return Err(Error::Mismatch);
        }
        let ids: Box<[_]> = client
            .iter()
            .copied()
            .filter(|id| {
                lookup(*id).is_some_and(|m| allow.contains(&m))
                    && (logic.ids.binary_search(id).is_ok() || msg.ids.binary_search(id).is_ok())
            })
            .collect();
        if ids.is_empty() {
            return Err(Error::Unpublished);
        }
        Ok(Self(ids))
    }

    pub fn ids(&self) -> &[u16] {
        &self.0
    }

    /// Replacement endpoints may not implicitly expand or shrink the pinned set.
    pub fn accepts(&self, endpoint: &Publication) -> bool {
        self.0.iter().all(|id| {
            lookup(*id).is_some_and(|m| {
                m.service() != endpoint.role || endpoint.ids.binary_search(id).is_ok()
            })
        })
    }

    pub fn request(&self, kind: u8, metadata: &[u8]) -> Result<Destination, Error> {
        let dest = Table(()).request(kind, metadata)?;
        if dest
            .rpc_id
            .is_some_and(|id| self.0.binary_search(&id).is_err())
        {
            return Err(Error::Unpublished);
        }
        Ok(dest)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{methods::*, TABLE_SHA256 as HASH};
    use super::*;
    use Service::*;

    #[test]
    fn peer_lists_are_canonical_and_role_scoped() {
        assert!(Publication::peer(Msg, "old", &[104]).is_err());
        for ids in [
            &[104, 104][..],
            &[105, 104],
            &[0],
            &[11],
            &[112],
            &[88],
            &[65535],
        ] {
            assert!(Publication::peer(Msg, HASH, ids).is_err());
        }
        assert!(Publication::peer(Msg, HASH, &[104; REQUEST_COUNT + 1]).is_err());
    }

    #[test]
    fn a_session_never_widens_and_the_receiver_can_withdraw() {
        let allow = [
            FILE_GET_URL,
            SYNC_SUBMIT,
            SYNC_GET_DIFFERENCE,
            FILE_CLAIM_EXISTING,
        ];
        let logic = Publication::local(Logic, &allow, &allow);
        assert_eq!(logic.ids(), &[88]);
        let msg = Publication::peer(Msg, HASH, &[104]).unwrap();
        let client = [88, 104, 105];
        let session = SessionRoutes::negotiate(HASH, &client, &allow, &logic, &msg).unwrap();
        assert_eq!(session.ids(), &[88, 104]);
        assert!(SessionRoutes::negotiate(HASH, &client, &[], &logic, &msg).is_err());
        assert!(SessionRoutes::negotiate(HASH, &client, &allow, &msg, &logic).is_err());
        assert!(SessionRoutes::negotiate(HASH, &[88, 88], &allow, &logic, &msg).is_err());
        assert!(SessionRoutes::negotiate("old", &client, &allow, &logic, &msg).is_err());
        let request = |n| session.request(17, &[0x91, 0, 2, 0, n]);
        assert_eq!(request(88).unwrap().service, Logic);
        assert_eq!(request(104).unwrap().service, Msg);
        assert!(session.accepts(&Publication::local(Msg, &allow, &allow)));
        assert_eq!(request(105), Err(Error::Unpublished));
        assert!(msg.check_rpc(104, "sync/submit").is_ok());
        assert!(msg.check_rpc(104, "file/get_url").is_err());
        let withdrawn = Publication::local(Msg, &allow, &[]);
        assert!(!session.accepts(&withdrawn));
        assert_eq!(
            withdrawn.check_rpc(104, "sync/submit"),
            Err(Error::Unpublished)
        );
    }
}
