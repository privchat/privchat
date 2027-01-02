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

// Size by the largest eligible wire ID, not the number of handlers. IDs
// may have gaps and legacy bindings must never become negotiable.
const WORDS: usize = {
    let methods = super::HANDLER_METHODS;
    let mut max = 0;
    let mut i = 0;
    while i < methods.len() {
        if methods[i].protocol() && methods[i].id() > max {
            max = methods[i].id();
        }
        i += 1;
    }
    max as usize / 64 + 1
};

#[derive(Clone, Debug)]
struct Membership([u64; WORDS]);

impl Membership {
    fn validated(ids: &[u16]) -> Self {
        let mut bits = [0; WORDS];
        for &id in ids {
            bits[id as usize / 64] |= 1u64 << (id % 64);
        }
        Self(bits)
    }

    #[inline]
    fn contains(&self, id: u16) -> bool {
        self.0
            .get(id as usize / 64)
            .is_some_and(|word| word & (1u64 << (id % 64)) != 0)
    }
}

/// Created once per endpoint generation, never from client-supplied role claims.
#[derive(Clone, Debug)]
pub struct Publication {
    role: Service,
    ids: Box<[u16]>,
    membership: Membership,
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
            membership: Membership::validated(&ids),
            ids: ids.into(),
        }
    }

    pub fn peer(role: Service, digest: &str, ids: &[u16]) -> Result<Self, Error> {
        validate(digest, ids, Some(role))?;
        Ok(Self {
            role,
            membership: Membership::validated(ids),
            ids: ids.into(),
        })
    }

    pub fn ids(&self) -> &[u16] {
        &self.ids
    }

    #[inline]
    pub fn contains(&self, id: u16) -> bool {
        self.membership.contains(id)
    }

    /// Use the live local publication, even if the Gate negotiated an older set.
    pub fn check_rpc(&self, id: u16, path: &str) -> Result<(), Error> {
        if !self.contains(id) {
            return Err(Error::Unpublished);
        }
        Table(()).check_rpc(self.role, id, path)
    }
}

#[derive(Debug)]
pub struct SessionRoutes(Box<[u16]>, Membership, bool);

impl SessionRoutes {
    /// Process only the metadata of a successful, bound authorization exchange.
    /// A valid offer with incomplete deployment coverage stays in legacy mode.
    pub fn authorize(
        mut metadata: &[u8],
        allow: &[Method],
        logic: &Publication,
        msg: &Publication,
    ) -> Result<Option<(Self, Vec<u8>)>, Error> {
        let mut offer = None;
        while !metadata.is_empty() {
            let [tag, hi, lo, rest @ ..] = metadata else {
                return Err(Error::Metadata);
            };
            let len = u16::from_be_bytes([*hi, *lo]) as usize;
            let (value, tail) = rest.split_at_checked(len).ok_or(Error::Metadata)?;
            match *tag {
                0x90 | 0x93 if offer.is_none() => offer = Some((*tag == 0x93, value)),
                0x90..=0x94 => return Err(Error::Metadata),
                _ => {}
            }
            metadata = tail;
        }
        let Some((selective, value)) = offer else {
            return Ok(None);
        };
        let len = value.len();
        if !(34..=32 + 2 * REQUEST_COUNT).contains(&len) || len % 2 != 0 {
            return Err(Error::Metadata);
        }
        let digest = hex::encode(&value[..32]);
        Table::pin(&digest)?;
        let ids: Vec<_> = value[32..]
            .chunks_exact(2)
            .map(|v| u16::from_be_bytes([v[0], v[1]]))
            .collect();
        let mut session = match Self::negotiate(&digest, &ids, allow, logic, msg) {
            Ok(session) if selective || session.ids() == ids => session,
            Ok(_) | Err(Error::Unpublished) => return Ok(None),
            Err(e) => return Err(e),
        };
        session.2 = selective;
        let len = 32 + session.ids().len() * 2;
        let mut ack = Vec::with_capacity(len + 3);
        ack.push(if selective { 0x94 } else { 0x92 });
        ack.extend_from_slice(&(len as u16).to_be_bytes());
        ack.extend_from_slice(&value[..32]);
        for id in session.ids() {
            ack.extend_from_slice(&id.to_be_bytes());
        }
        Ok(Some((session, ack)))
    }

    /// Only v2 allows unmarked RPCs to retain their original Msg ingress.
    pub fn allows_unmarked(&self) -> bool {
        self.2
    }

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
                    && (logic.contains(*id) || msg.contains(*id))
            })
            .collect();
        if ids.is_empty() {
            return Err(Error::Unpublished);
        }
        let membership = Membership::validated(&ids);
        Ok(Self(ids, membership, false))
    }

    pub fn ids(&self) -> &[u16] {
        &self.0
    }

    /// Replacement endpoints may not implicitly expand or shrink the pinned set.
    pub fn accepts(&self, endpoint: &Publication) -> bool {
        self.0.iter().all(|id| {
            lookup(*id).is_some_and(|m| m.service() != endpoint.role || endpoint.contains(*id))
        })
    }

    pub fn request(&self, kind: u8, metadata: &[u8]) -> Result<Destination, Error> {
        let dest = Table(()).request(kind, metadata)?;
        if dest.rpc_id.is_some_and(|id| !self.1.contains(id)) {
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
    fn selective_offer_never_changes_strict_sessions() {
        let allowed = [STICKER_PACKAGE_LIST, STICKER_PACKAGE_DETAIL];
        let logic = Publication::local(Logic, &allowed, &allowed);
        let msg = Publication::local(Msg, &[], &[]);
        let auth = |b: &[u8]| SessionRoutes::authorize(b, &allowed, &logic, &msg);
        let mut offer = vec![0x90, 0, 38];
        offer.extend(hex::decode(HASH).unwrap());
        offer.extend([0, 75, 0, 94, 0, 95]);
        assert!(auth(&offer).unwrap().is_none());
        let strict = offer.clone();
        offer[0] = 0x93;
        assert!(auth(&[strict, offer.clone()].concat()).is_err());
        let (routes, ack) = auth(&offer).unwrap().unwrap();
        assert!(routes.allows_unmarked());
        assert_eq!(&ack[..3], &[0x94, 0, 36]);
        assert_eq!(&ack[35..], &[0, 94, 0, 95]);
        assert!(routes.request(17, &[0x91, 0, 2, 0, 75]).is_err());
        assert!(routes.request(17, &[0x91, 0, 2, 0, 94]).is_ok());
        assert!(routes.request(17, &ack).is_err());
        assert!(auth(&ack).is_err());
        offer[36] = 94;
        assert!(auth(&offer).is_err());
        let mut exact = ack;
        exact[0] = 0x90;
        assert!(!auth(&exact).unwrap().unwrap().0.allows_unmarked());
    }

    #[test]
    fn membership_matches_sorted_ids_for_every_wire_value() {
        let all = super::super::HANDLER_METHODS;
        for role in [Logic, Msg] {
            let local = Publication::local(role, all, all);
            let peer = Publication::peer(role, HASH, local.ids()).unwrap();
            for id in 0..=u16::MAX {
                let expected = local.ids().binary_search(&id).is_ok();
                assert_eq!(local.contains(id), expected);
                assert_eq!(peer.contains(id), expected);
            }
        }
    }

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

#[cfg(all(test, feature = "group-records"))]
mod interoperability {
    use super::*;
    use crate::gate_routes::{methods::*, TABLE_SHA256};
    use privchat_protocol::rpc::routing;

    #[test]
    fn public_protocol_and_gate_agree_for_every_request() {
        assert_eq!(TABLE_SHA256, routing::TABLE_SHA256);
        let methods: Vec<_> = routing::REQUEST_IDS
            .iter()
            .map(|&id| lookup(id).unwrap())
            .collect();
        assert_eq!(methods.len(), REQUEST_COUNT);
        let logic = Publication::local(Service::Logic, &methods, &methods);
        let msg = Publication::local(Service::Msg, &methods, &methods);
        let auth = |data: &[u8]| SessionRoutes::authorize(data, &methods, &logic, &msg);
        assert!(auth(&[]).unwrap().is_none());
        let client = routing::Offer::new(5, routing::REQUEST_IDS).unwrap();
        let data = client.metadata();
        assert!(SessionRoutes::authorize(&data, &methods[1..], &logic, &msg)
            .unwrap()
            .is_none());
        for n in 1..data.len() {
            assert!(auth(&data[..n]).is_err());
        }
        assert!(auth(&[data.as_slice(), data.as_slice()].concat()).is_err());
        let mut bad = data.clone();
        bad[3] ^= 1;
        assert!(auth(&bad).is_err());
        let (gate, ack) = auth(&data).unwrap().unwrap();
        assert!(auth(&ack).is_err());
        let session = client.confirm(5, &ack).unwrap().unwrap();
        for method in &methods {
            let tag = session.request_metadata(5, method.path()).unwrap();
            let dest = gate.request(17, &tag).unwrap();
            assert_eq!(dest.rpc_id, Some(method.id()));
            assert_eq!(dest.service, method.service());
            assert!(auth(&tag).is_err());
            assert!(gate.request(17, &[&tag[..], &ack[..]].concat()).is_err());
        }
    }
}
