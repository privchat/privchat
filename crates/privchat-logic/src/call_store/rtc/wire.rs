use super::{execute, CallConfig, Failure, Outcome, Request, Tx};
use anyhow::{ensure, Result};
use bincode::Options;
use privchat_internal::directory_link::moderation::{Remote, MAX_CHANGE};
use uuid::Uuid;
fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_big_endian()
        .with_limit(MAX_CHANGE as u64)
        .reject_trailing_bytes()
}
pub(crate) async fn serve(
    tx: &mut Tx<'_>,
    data: &[u8],
    regional: bool,
    config: &CallConfig,
) -> Result<Vec<u8>> {
    let (nonce, mode, request): (Uuid, bool, Request) = codec().deserialize(data)?;
    ensure!(mode == regional, "RTC request mode mismatch");
    let result = execute(tx, config, request, false).await;
    // Database failures abort the writer transaction. Discovery unavailability
    // also returns a generic transport failure without any settings.
    ensure!(
        !matches!(result, Err(Failure::Unavailable)),
        "RTC unavailable"
    );
    Ok(codec().serialize(&(nonce, mode, result))?)
}
pub async fn remote(link: &Remote<'_>, regional: bool, request: &Request) -> Result<Outcome> {
    let nonce = Uuid::new_v4();
    let data = codec().serialize(&(nonce, regional, request))?;
    let bytes = link.call_rtc(&data, regional).await?;
    let (echo, mode, result): (Uuid, bool, Outcome) = codec().deserialize(&bytes)?;
    ensure!(nonce == echo && regional == mode, "RTC response mismatch");
    if let Ok(view) = &result {
        ensure!(
            !view.revision.is_empty() && view.admin.is_some() != matches!(request, Request::Public),
            "RTC response scope mismatch"
        );
        if let Request::Update(change) = request {
            ensure!(
                view.revision != change.expected_revision
                    && matches!(&view.admin,Some((settings,true)) if settings==&change.settings),
                "RTC update mismatch"
            );
        }
    }
    Ok(result)
}
