//! Negotiated rpc_route_id_v1 only. Transport verifies direction and binding.
//! Do not reinterpret legacy metadata, responses or internal operations here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Service {
    Logic,
    Msg,
}
enum Action {
    Reject,
    Pending,
    Downlink,
    Rpc,
    Logic,
    Msg,
}
/// A registered request contract. Only generated constants can construct one.
/// A protocol declaration alone does not advertise a handler.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Method {
    id: u16,
    path: &'static str,
    domain: &'static str,
    service: Service,
    protocol: bool,
}
impl Method {
    pub const fn id(self) -> u16 {
        self.id
    }
    pub const fn path(self) -> &'static str {
        self.path
    }
    pub const fn domain(self) -> &'static str {
        self.domain
    }
    pub const fn service(self) -> Service {
        self.service
    }
    pub const fn protocol(self) -> bool {
        self.protocol
    }
}
include!("gate_routes/table.rs");
mod capabilities;
pub use capabilities::{Publication, SessionRoutes};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Table(());
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Destination {
    pub service: Service,
    pub rpc_id: Option<u16>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Version,
    Direction,
    Unknown,
    Metadata,
    Mismatch,
    Unpublished,
}

impl Table {
    /// Pin once per session after capability negotiation.
    pub fn pin(digest: &str) -> Result<Self, Error> {
        if digest != TABLE_SHA256 {
            return Err(Error::Version);
        }
        Ok(Self(()))
    }
    /// Ignore unrelated TLVs without copying them to the backend.
    fn request(self, kind: u8, mut metadata: &[u8]) -> Result<Destination, Error> {
        let action = action(kind);
        let mut id = None;
        while !metadata.is_empty() {
            let [tag, hi, lo, rest @ ..] = metadata else {
                return Err(Error::Metadata);
            };
            let len = u16::from_be_bytes([*hi, *lo]) as usize;
            let (value, tail) = rest.split_at_checked(len).ok_or(Error::Metadata)?;
            metadata = tail;
            if matches!(*tag, 0x90 | 0x92..=0x94) {
                return Err(Error::Direction);
            }
            if *tag == 0x91 {
                if id.is_some() || !matches!(action, Action::Rpc) {
                    return Err(Error::Metadata);
                }
                id = Some(u16::from_be_bytes(
                    value.try_into().map_err(|_| Error::Metadata)?,
                ));
            }
        }
        let service = match action {
            Action::Logic => Service::Logic,
            Action::Msg => Service::Msg,
            Action::Rpc => {
                lookup(id.ok_or(Error::Metadata)?)
                    .ok_or(Error::Unknown)?
                    .service
            }
            Action::Reject => return Err(Error::Unknown),
            Action::Pending | Action::Downlink => return Err(Error::Direction),
        };
        Ok(Destination {
            service,
            rpc_id: id,
        })
    }
    /// Receiver checks decoded route before authorization and execution.
    fn check_rpc(self, receiver: Service, id: u16, route: &str) -> Result<(), Error> {
        match lookup(id) {
            Some(method) if method.path == route && method.service == receiver => Ok(()),
            _ => Err(Error::Mismatch),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handler_slots_cover_only_declared_requests() {
        let mut slots = vec![None; 65536];
        for (i, method) in HANDLER_METHODS.iter().enumerate() {
            assert!(slots[usize::from(method.id())].replace(i).is_none());
            assert_eq!(slot_by_path(method.path()), Some(i));
            assert_eq!(lookup(method.id()), method.protocol().then_some(*method));
            assert_eq!(slot_by_path(&format!("{}/", method.path())), None);
        }
        for id in 0..=u16::MAX {
            assert_eq!(slot_by_id(id), slots[usize::from(id)]);
        }
        for key in ["", "call/state", "Sync/submit", "sync/submit\0", "同步/提交"] {
            assert_eq!(slot_by_path(key), None);
        }
    }

    #[test]
    fn contract_vectors_and_receiver_checks() {
        assert_eq!(Table::pin(""), Err(Error::Version));
        let t = Table::pin(TABLE_SHA256).unwrap();
        for (id, route, service) in [
            (37u8, "group/settings/get", Service::Logic),
            (79, "account/auth/login", Service::Logic),
            (88, "file/get_url", Service::Logic),
            (104, "sync/submit", Service::Msg),
        ] {
            let target = t.request(17, &[1, 0, 1, 42, 0x91, 0, 2, 0, id]).unwrap();
            assert_eq!(
                target,
                Destination {
                    service,
                    rpc_id: Some(id.into())
                }
            );
            assert!(t.check_rpc(service, id.into(), route).is_ok());
            assert!(t.check_rpc(service, id.into(), "").is_err());
            let other = if service == Service::Logic {
                Service::Msg
            } else {
                Service::Logic
            };
            assert!(t.check_rpc(other, id.into(), route).is_err());
        }
    }
    #[test]
    fn reject_ambiguous_truncated_or_wrong_direction() {
        let t = Table::pin(TABLE_SHA256).unwrap();
        let field = [0x91, 0, 2, 0, 104];
        for n in 0..field.len() {
            assert!(t.request(17, &field[..n]).is_err())
        }
        assert!(t.request(17, &[field, field].concat()).is_err());
        assert!(t.request(17, &[0x91, 0, 1, 104]).is_err());
        assert!(t.request(17, &[0x91, 0, 2, 0, 104, 1]).is_err());
        for id in [0u16, 11, 112, 117, 65535] {
            let [hi, lo] = id.to_be_bytes();
            assert!(t.request(17, &[0x91, 0, 2, hi, lo]).is_err());
        }
        for kind in 0..=255u8 {
            assert_eq!(t.request(kind, &field).is_ok(), kind == 17);
            assert_eq!(
                t.request(kind, &[]).is_ok(),
                matches!(kind, 1 | 3 | 5 | 11 | 13 | 19)
            );
        }
    }
}
