use super::*;
use orkestr_v2_store_sqlite::ResourceError;
use std::os::unix::fs::MetadataExt;

const PATH: &str = "/internal/v1/capability-effects/app-links";

pub(in crate::capability) fn router() -> Router<AppState> {
    Router::new().route(PATH, post(publish))
}

async fn publish(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<
    Json<orkestr_v2_store_sqlite::capability_registry::read::publication::PublicationReceipt>,
    Error,
> {
    let token = crate::capability_read_http::read_token(&headers)?;
    if !body.is_empty() {
        return Err(capability_registry_http::failure(ResourceError::Invalid));
    }
    let links = state.app_links;
    let source = links
        .publication_source
        .ok_or_else(|| capability_registry_http::failure(ResourceError::NotFound))?;
    let receipt = state
        .store
        .publish_app_links(token, move |has_publication| {
            let catalog = read_source(&source)?;
            let baseline = if has_publication {
                None
            } else {
                links.path.as_deref().and_then(|path| {
                    crate::private_file::read(path, catalog::MAX_FILE, false)
                        .ok()
                        .flatten()
                })
            };
            Ok((catalog, baseline))
        })
        .await
        .map_err(capability_registry_http::failure)?;
    Ok(Json(receipt))
}

fn read_source(source: &Path) -> Result<String, ResourceError> {
    let uid = rustix::process::geteuid().as_raw();
    if !source.is_absolute()
        || source
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(ResourceError::Invalid);
    }
    for dir in source.ancestors().skip(1) {
        let meta = dir
            .symlink_metadata()
            .map_err(|_| ResourceError::Unavailable)?;
        if !meta.is_dir() || ![0, uid].contains(&meta.uid()) || meta.mode() & 0o022 != 0 {
            return Err(ResourceError::Invalid);
        }
    }
    let content = crate::private_file::read(source, catalog::MAX_FILE, false)
        .map_err(|_| ResourceError::Invalid)?
        .ok_or(ResourceError::NotFound)?;
    catalog::validate_publication(&content).map_err(|_| ResourceError::Invalid)?;
    Ok(content)
}
