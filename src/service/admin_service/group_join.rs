use crate::regional::{self, Image, SubmitImage};
use crate::repository::PgMessageRepository;
use anyhow::{ensure, Result};
use privchat_internal::directory_link::moderation::{Remote, MAX_COMMIT};
use privchat_logic::membership::join_notice;

fn check_subject(data: &[u8]) -> Result<()> {
    match data {
        [1, 2] => Err(join_notice::SubjectError::Missing.into()),
        [1, 3] => Err(join_notice::SubjectError::System.into()),
        _ => Ok(()),
    }
}

pub(crate) fn decode_plan(data: &[u8], ids: [i64; 3]) -> Result<Option<Image>> {
    check_subject(data)?;
    if data == [1, 0] {
        return Ok(None);
    }
    ensure!(
        data.len() <= MAX_COMMIT && data.starts_with(&[1, 1]),
        "invalid join plan reply"
    );
    let image: Image = serde_json::from_slice(&data[2..])?;
    join_notice::verify_ids(&image, ids)?;
    Ok(Some(image))
}

fn decode_commit(data: &[u8], id: i64) -> Result<bool> {
    check_subject(data)?;
    if data == [1, 0] {
        return Ok(false);
    }
    ensure!(
        data.starts_with(&[1, 1]) && data[2..] == id.to_be_bytes(),
        "unconfirmed join commit"
    );
    Ok(true)
}

/// Hold order through rollback-only planning, proposal and projection. Never
/// retry an ambiguous remote commit against an embedded writer.
pub(crate) async fn commit(
    repo: &PgMessageRepository,
    view: Option<&privchat_internal::directory_agent::View>,
    group: u64,
    user: u64,
) -> Result<Option<u64>> {
    let _order = regional::order().await?;
    let id = crate::infra::next_message_id();
    let ids = [
        i64::try_from(group)?,
        i64::try_from(user)?,
        i64::try_from(id)?,
    ];
    let regional = regional::enabled();
    let remote = if regional {
        view
    } else {
        repo.commit_view()
    }
    .map(|view| Remote {
        view,
        trace: crate::context::current_trace_id().unwrap_or_else(uuid::Uuid::new_v4),
    });
    if regional {
        let image = match remote {
            Some(client) => decode_plan(&client.group_join(ids, true).await?, ids)?,
            None => join_notice::plan(repo.embedded_pool()?, ids).await?,
        };
        let Some(image) = image else { return Ok(None) };
        image.submit_projected().await?;
        Ok(Some(id))
    } else {
        let inserted = match remote {
            Some(client) => decode_commit(&client.group_join(ids, false).await?, ids[2])?,
            None => join_notice::standalone(repo.embedded_pool()?, ids).await?,
        };
        Ok(inserted.then_some(id))
    }
}

#[test]
fn refusal_and_wrong_id_are_not_confirmations() {
    for (code, error) in [
        (2, join_notice::SubjectError::Missing),
        (3, join_notice::SubjectError::System),
    ] {
        let data = [1, code];
        assert_eq!(
            decode_commit(&data, 3)
                .unwrap_err()
                .downcast_ref::<join_notice::SubjectError>(),
            Some(&error)
        );
        assert_eq!(
            decode_plan(&data, [1, 2, 3])
                .err()
                .unwrap()
                .downcast_ref::<join_notice::SubjectError>(),
            Some(&error)
        );
    }
    assert!(!decode_commit(&[1, 0], 3).unwrap());
    let mut ok = vec![1, 1];
    ok.extend_from_slice(&3i64.to_be_bytes());
    assert!(decode_commit(&ok, 3).unwrap());
    assert!(decode_commit(&ok, 4).is_err());
    for data in [&[][..], &[0], &[1], &[1, 0, 1], &[1, 1]] {
        assert!(decode_commit(data, 3).is_err());
        assert!(decode_plan(data, [1, 2, 3]).is_err());
    }
}
