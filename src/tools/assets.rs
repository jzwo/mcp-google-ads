use std::collections::HashSet;
use std::fs;
use std::path::Path;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::config::Config;
use crate::error::{McpGoogleAdsError, Result};
use crate::safety::guards::check_blocked_operation;
use crate::safety::preview::{store_plan, ChangePlan};

/// Maximum raw image file size accepted by Google Ads ImageAsset (5,120 KB).
pub const MAX_IMAGE_ASSET_BYTES: usize = 5_242_880;

/// Maximum number of images accepted in a single `upload_image_assets` batch.
pub const MAX_BATCH_IMAGE_ASSETS: usize = 20;

/// Maximum combined raw image size per `upload_image_assets` batch (16 MiB),
/// keeping the base64 JSON mutate payload safely under HTTP body limits.
pub const MAX_BATCH_IMAGE_TOTAL_BYTES: usize = 16 * 1024 * 1024;

/// Maximum number of asset link operations in a single batch link plan.
pub const MAX_BATCH_ASSET_LINKS: usize = 200;

/// Single image entry for `upload_image_assets`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImageAssetInput {
    /// Name for the asset (e.g. "01_industry_1x1").
    pub asset_name: String,
    /// Local path to a JPEG, PNG, or GIF file (max 5120 KB).
    /// Mutually exclusive with `image_data_base64`.
    pub file_path: Option<String>,
    /// Base64-encoded image data.
    /// Mutually exclusive with `file_path`.
    pub image_data_base64: Option<String>,
}

/// Single campaign-to-asset binding for `link_assets_to_campaign`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CampaignAssetLinkInput {
    /// Campaign ID to attach the asset to.
    pub campaign_id: String,
    /// Existing asset ID (from `upload_image_asset` / `upload_image_assets` or asset library).
    pub asset_id: String,
    /// Campaign asset field type (e.g. `AD_IMAGE`, `SITELINK`, `CALLOUT`, `BUSINESS_LOGO`).
    pub field_type: String,
}

/// Single ad-group-to-asset binding for `link_assets_to_ad_group`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AdGroupAssetLinkInput {
    /// Ad group ID to attach the asset to.
    pub ad_group_id: String,
    /// Existing asset ID (from `upload_image_asset` / `upload_image_assets` or asset library).
    pub asset_id: String,
    /// Ad group asset field type (e.g. `AD_IMAGE`, `SITELINK`, `CALLOUT`, `STRUCTURED_SNIPPET`).
    pub field_type: String,
}

/// Single account-level asset binding for `link_assets_to_customer`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CustomerAssetLinkInput {
    /// Existing asset ID (from `upload_text_asset`, `upload_image_asset`, `draft_sitelinks`, or asset library).
    pub asset_id: String,
    /// Customer asset field type (e.g. `SITELINK`, `CALLOUT`, `STRUCTURED_SNIPPET`,
    /// `BUSINESS_NAME`, `BUSINESS_LOGO`, `AD_IMAGE`).
    pub field_type: String,
}

/// Customer-level (account-level) asset field types accepted by `link_assets_to_customer`.
pub const VALID_CUSTOMER_ASSET_FIELD_TYPES: &[&str] = &[
    "SITELINK",
    "CALL",
    "MOBILE_APP",
    "CALLOUT",
    "STRUCTURED_SNIPPET",
    "PRICE",
    "PROMOTION",
    "AD_IMAGE",
    "LEAD_FORM",
    "BUSINESS_NAME",
    "BUSINESS_LOGO",
    "HOTEL_CALLOUT",
    "CALL_TO_ACTION_SELECTION",
    "BUSINESS_MESSAGE",
];

struct ResolvedImageInput {
    base64_data: String,
    raw_size_bytes: Option<usize>,
    file_path: Option<String>,
    mime_type: Option<&'static str>,
    source: &'static str,
}

/// Detect Google Ads supported image format (JPEG, PNG, GIF) from magic bytes.
fn detect_image_mime_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 8 && bytes[..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("image/png");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    None
}

/// Standard RFC 4648 base64 encoding with `=` padding.
fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, remainder) = input.as_chunks::<3>();

    for chunk in chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
    }

    match remainder {
        [a] => {
            let n = u32::from(*a) << 16;
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
            out.push('=');
        }
        _ => {}
    }

    out
}

fn resolve_image_input(
    image_data_base64: Option<&str>,
    file_path: Option<&str>,
) -> Result<ResolvedImageInput> {
    match (image_data_base64, file_path) {
        (Some(_), Some(_)) => Err(McpGoogleAdsError::Validation(
            "Provide either 'image_data_base64' or 'file_path', not both".to_string(),
        )),
        (None, None) => Err(McpGoogleAdsError::Validation(
            "Provide either 'image_data_base64' or 'file_path'".to_string(),
        )),
        (Some(raw_b64), None) => {
            let trimmed = raw_b64.trim();
            if trimmed.is_empty() {
                return Err(McpGoogleAdsError::Validation(
                    "Image data (base64) cannot be empty".to_string(),
                ));
            }
            Ok(ResolvedImageInput {
                base64_data: trimmed.to_string(),
                raw_size_bytes: None,
                file_path: None,
                mime_type: None,
                source: "base64",
            })
        }
        (None, Some(raw_path)) => {
            let trimmed = raw_path.trim();
            if trimmed.is_empty() {
                return Err(McpGoogleAdsError::Validation(
                    "file_path cannot be empty".to_string(),
                ));
            }

            let path = Path::new(trimmed);
            let meta = fs::metadata(path).map_err(|e| {
                McpGoogleAdsError::Validation(format!(
                    "Cannot access image file '{}': {}",
                    trimmed, e
                ))
            })?;

            if !meta.is_file() {
                return Err(McpGoogleAdsError::Validation(format!(
                    "Path '{}' is not a regular file",
                    trimmed
                )));
            }

            if meta.len() == 0 {
                return Err(McpGoogleAdsError::Validation(format!(
                    "Image file '{}' is empty",
                    trimmed
                )));
            }

            if meta.len() > MAX_IMAGE_ASSET_BYTES as u64 {
                return Err(McpGoogleAdsError::Validation(format!(
                    "Image file '{}' is {} bytes, exceeding Google Ads max image asset size of {} bytes (5120 KB)",
                    trimmed,
                    meta.len(),
                    MAX_IMAGE_ASSET_BYTES
                )));
            }

            let bytes = fs::read(path).map_err(|e| {
                McpGoogleAdsError::Validation(format!(
                    "Cannot read image file '{}': {}",
                    trimmed, e
                ))
            })?;

            if bytes.is_empty() {
                return Err(McpGoogleAdsError::Validation(format!(
                    "Image file '{}' is empty",
                    trimmed
                )));
            }

            if bytes.len() > MAX_IMAGE_ASSET_BYTES {
                return Err(McpGoogleAdsError::Validation(format!(
                    "Image file '{}' is {} bytes, exceeding Google Ads max image asset size of {} bytes (5120 KB)",
                    trimmed,
                    bytes.len(),
                    MAX_IMAGE_ASSET_BYTES
                )));
            }

            let mime = detect_image_mime_type(&bytes).ok_or_else(|| {
                McpGoogleAdsError::Validation(format!(
                    "File '{}' is not a supported image format (only JPEG, PNG, and GIF are accepted by Google Ads)",
                    trimmed
                ))
            })?;

            let base64_data = encode_base64(&bytes);
            Ok(ResolvedImageInput {
                base64_data,
                raw_size_bytes: Some(bytes.len()),
                file_path: Some(trimmed.to_string()),
                mime_type: Some(mime),
                source: "file_path",
            })
        }
    }
}

fn build_image_change_summary(
    asset_name: &str,
    resolved: &ResolvedImageInput,
) -> serde_json::Value {
    let mut summary = json!({
        "asset_name": asset_name,
        "asset_type": "IMAGE",
        "source": resolved.source,
        "data_size_bytes": resolved.base64_data.len()
    });
    if let Some(obj) = summary.as_object_mut() {
        if let Some(ref fp) = resolved.file_path {
            obj.insert("file_path".to_string(), json!(fp));
        }
        if let Some(raw_len) = resolved.raw_size_bytes {
            obj.insert("raw_size_bytes".to_string(), json!(raw_len));
        }
        if let Some(mime) = resolved.mime_type {
            obj.insert("mime_type".to_string(), json!(mime));
        }
    }
    summary
}

/// Upload an image asset from base64 data.
///
/// Kept for backwards compatibility with direct library callers; MCP callers
/// invoke [`upload_image_asset_from_input`], which also accepts `file_path`.
///
/// Returns a ChangePlan preview that must be confirmed via `confirm_and_apply`.
pub fn upload_image_asset(
    config: &Config,
    customer_id: &str,
    asset_name: &str,
    image_data_base64: &str,
) -> Result<serde_json::Value> {
    upload_image_asset_from_input(
        config,
        customer_id,
        asset_name,
        Some(image_data_base64),
        None,
    )
}

/// Upload an image asset from either a local `file_path` (preferred for full
/// quality without sending base64 through LLM context) or `image_data_base64`.
///
/// Exactly one of `image_data_base64` or `file_path` must be supplied.
/// Returns a ChangePlan preview that must be confirmed via `confirm_and_apply`.
pub fn upload_image_asset_from_input(
    config: &Config,
    customer_id: &str,
    asset_name: &str,
    image_data_base64: Option<&str>,
    file_path: Option<&str>,
) -> Result<serde_json::Value> {
    check_blocked_operation("upload_image_asset", &config.safety)?;

    let asset_name = asset_name.trim();
    if asset_name.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "Asset name cannot be empty".to_string(),
        ));
    }

    let resolved = resolve_image_input(image_data_base64, file_path)?;
    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);

    let operation = json!({
        "assetOperation": {
            "create": {
                "name": asset_name,
                "type": "IMAGE",
                "imageAsset": {
                    "data": resolved.base64_data
                }
            }
        }
    });

    let changes = build_image_change_summary(asset_name, &resolved);

    let plan = ChangePlan::new(
        "upload_image_asset".to_string(),
        "asset".to_string(),
        "new".to_string(),
        cid,
        changes,
        false,
        vec![operation],
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// Upload a batch of image assets (1..=20 items, max 16 MiB combined raw size)
/// in a single atomic `googleAds:mutate` ChangePlan.
///
/// Each item provides `asset_name` plus either `file_path` or `image_data_base64`.
/// On `confirm_and_apply`, `responses[i].assetResult.resourceName` maps 1:1 to
/// `images[i]` in input order.
pub fn upload_image_assets(
    config: &Config,
    customer_id: &str,
    images: &[ImageAssetInput],
) -> Result<serde_json::Value> {
    check_blocked_operation("upload_image_assets", &config.safety)?;

    if images.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "images cannot be empty".to_string(),
        ));
    }

    if images.len() > MAX_BATCH_IMAGE_ASSETS {
        return Err(McpGoogleAdsError::Validation(format!(
            "Too many images in a single batch ({}): maximum is {}. Split into smaller batches.",
            images.len(),
            MAX_BATCH_IMAGE_ASSETS
        )));
    }

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);
    let mut operations = Vec::with_capacity(images.len());
    let mut summaries = Vec::with_capacity(images.len());
    let mut total_raw_bytes: usize = 0;
    let mut total_base64_bytes: usize = 0;

    for (idx, item) in images.iter().enumerate() {
        let name = item.asset_name.trim();
        if name.is_empty() {
            return Err(McpGoogleAdsError::Validation(format!(
                "Image at index {} has an empty asset_name",
                idx
            )));
        }

        let resolved =
            resolve_image_input(item.image_data_base64.as_deref(), item.file_path.as_deref())
                .map_err(|e| {
                    McpGoogleAdsError::Validation(format!(
                        "Image at index {} ('{}'): {}",
                        idx, name, e
                    ))
                })?;

        let approx_raw = resolved
            .raw_size_bytes
            .unwrap_or_else(|| (resolved.base64_data.len() / 4) * 3);
        total_raw_bytes = total_raw_bytes.saturating_add(approx_raw);
        if total_raw_bytes > MAX_BATCH_IMAGE_TOTAL_BYTES {
            return Err(McpGoogleAdsError::Validation(format!(
                "Combined raw image size ({} bytes) exceeds batch limit of {} bytes (16 MiB) at index {} ('{}'). Split into smaller batches.",
                total_raw_bytes, MAX_BATCH_IMAGE_TOTAL_BYTES, idx, name
            )));
        }

        total_base64_bytes = total_base64_bytes.saturating_add(resolved.base64_data.len());
        summaries.push(build_image_change_summary(name, &resolved));
        operations.push(json!({
            "assetOperation": {
                "create": {
                    "name": name,
                    "type": "IMAGE",
                    "imageAsset": {
                        "data": resolved.base64_data
                    }
                }
            }
        }));
    }

    let changes = json!({
        "count": operations.len(),
        "total_raw_size_bytes": total_raw_bytes,
        "total_base64_size_bytes": total_base64_bytes,
        "images": summaries
    });

    let plan = ChangePlan::new(
        "upload_image_assets".to_string(),
        "asset".to_string(),
        format!("batch_{}", operations.len()),
        cid,
        changes,
        false,
        operations,
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// Upload a text asset.
///
/// Creates a reusable text asset that can be linked to campaigns or asset groups.
///
/// Returns a ChangePlan preview that must be confirmed via `confirm_and_apply`.
pub fn upload_text_asset(
    config: &Config,
    customer_id: &str,
    asset_name: &str,
    text_content: &str,
) -> Result<serde_json::Value> {
    check_blocked_operation("upload_text_asset", &config.safety)?;

    if asset_name.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "Asset name cannot be empty".to_string(),
        ));
    }

    if text_content.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "Text content cannot be empty".to_string(),
        ));
    }

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);

    let operation = json!({
        "assetOperation": {
            "create": {
                "name": asset_name,
                "textAsset": {
                    "text": text_content
                }
            }
        }
    });

    let changes = json!({
        "asset_name": asset_name,
        "asset_type": "TEXT",
        "text_content": text_content
    });

    let plan = ChangePlan::new(
        "upload_text_asset".to_string(),
        "asset".to_string(),
        "new".to_string(),
        cid,
        changes,
        false,
        vec![operation],
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// Asset group field types accepted by `link_asset_to_asset_group`.
///
/// Performance Max rejects any other field type on an `assetGroupAsset`, and the
/// API error for a bad one is opaque, so we reject client-side instead.
pub const VALID_ASSET_GROUP_FIELD_TYPES: &[&str] = &[
    "HEADLINE",
    "DESCRIPTION",
    "LONG_HEADLINE",
    "BUSINESS_NAME",
    "MARKETING_IMAGE",
    "SQUARE_MARKETING_IMAGE",
    "PORTRAIT_MARKETING_IMAGE",
    "LOGO",
    "LANDSCAPE_LOGO",
    "YOUTUBE_VIDEO",
    "CALL_TO_ACTION_SELECTION",
];

/// Link an existing asset to a Performance Max asset group.
///
/// `upload_image_asset` only creates the asset — it lands in the account's asset
/// library unattached. A PMax asset group with no MARKETING_IMAGE,
/// SQUARE_MARKETING_IMAGE and LOGO is "Not eligible" and never serves, so this
/// is the step that actually makes an asset group deliverable.
///
/// Returns a ChangePlan preview that must be confirmed via `confirm_and_apply`.
pub fn link_asset_to_asset_group(
    config: &Config,
    customer_id: &str,
    asset_group_id: &str,
    asset_id: &str,
    field_type: &str,
) -> Result<serde_json::Value> {
    check_blocked_operation("link_asset_to_asset_group", &config.safety)?;

    if asset_group_id.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "Asset group ID cannot be empty".to_string(),
        ));
    }

    if asset_id.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "Asset ID cannot be empty".to_string(),
        ));
    }

    let field_type = field_type.to_uppercase();
    if !VALID_ASSET_GROUP_FIELD_TYPES.contains(&field_type.as_str()) {
        return Err(McpGoogleAdsError::Validation(format!(
            "Invalid asset group field type '{}'. Must be one of: {}",
            field_type,
            VALID_ASSET_GROUP_FIELD_TYPES.join(", ")
        )));
    }

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);

    let operation = json!({
        "assetGroupAssetOperation": {
            "create": {
                "assetGroup": format!("customers/{}/assetGroups/{}", cid, asset_group_id),
                "asset": format!("customers/{}/assets/{}", cid, asset_id),
                "fieldType": field_type
            }
        }
    });

    let changes = json!({
        "asset_group_id": asset_group_id,
        "asset_id": asset_id,
        "field_type": field_type
    });

    let plan = ChangePlan::new(
        "link_asset_to_asset_group".to_string(),
        "asset_group_asset".to_string(),
        asset_group_id.to_string(),
        cid,
        changes,
        false,
        vec![operation],
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// Campaign asset field types accepted by `link_asset_to_campaign`.
pub const VALID_CAMPAIGN_ASSET_FIELD_TYPES: &[&str] = &[
    "SITELINK",
    "CALL",
    "MOBILE_APP",
    "CALLOUT",
    "STRUCTURED_SNIPPET",
    "PRICE",
    "PROMOTION",
    "AD_IMAGE",
    "LEAD_FORM",
    "BUSINESS_NAME",
    "BUSINESS_LOGO",
    "HOTEL_CALLOUT",
    "CALL_TO_ACTION_SELECTION",
];

/// Link an existing asset to a campaign (e.g. `AD_IMAGE`, `BUSINESS_LOGO`,
/// `SITELINK`, `CALLOUT`, `STRUCTURED_SNIPPET`).
///
/// Use this for Search or Display campaigns when reusing an existing account
/// asset ID or attaching an image uploaded via `upload_image_asset`.
///
/// Returns a ChangePlan preview that must be confirmed via `confirm_and_apply`.
pub fn link_asset_to_campaign(
    config: &Config,
    customer_id: &str,
    campaign_id: &str,
    asset_id: &str,
    field_type: &str,
) -> Result<serde_json::Value> {
    check_blocked_operation("link_asset_to_campaign", &config.safety)?;

    let campaign_id = campaign_id.trim();
    if campaign_id.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "Campaign ID cannot be empty".to_string(),
        ));
    }

    let asset_id = asset_id.trim();
    if asset_id.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "Asset ID cannot be empty".to_string(),
        ));
    }

    let field_type = field_type.trim().to_uppercase();
    if !VALID_CAMPAIGN_ASSET_FIELD_TYPES.contains(&field_type.as_str()) {
        return Err(McpGoogleAdsError::Validation(format!(
            "Invalid campaign asset field type '{}'. Must be one of: {}",
            field_type,
            VALID_CAMPAIGN_ASSET_FIELD_TYPES.join(", ")
        )));
    }

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);

    let operation = json!({
        "campaignAssetOperation": {
            "create": {
                "campaign": format!("customers/{}/campaigns/{}", cid, campaign_id),
                "asset": format!("customers/{}/assets/{}", cid, asset_id),
                "fieldType": field_type
            }
        }
    });

    let changes = json!({
        "campaign_id": campaign_id,
        "asset_id": asset_id,
        "field_type": field_type
    });

    let plan = ChangePlan::new(
        "link_asset_to_campaign".to_string(),
        "campaign_asset".to_string(),
        format!("{}~{}", campaign_id, asset_id),
        cid,
        changes,
        false,
        vec![operation],
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// Ad group asset field types accepted by `link_asset_to_ad_group`.
pub const VALID_AD_GROUP_ASSET_FIELD_TYPES: &[&str] = &[
    "SITELINK",
    "CALL",
    "MOBILE_APP",
    "CALLOUT",
    "STRUCTURED_SNIPPET",
    "PRICE",
    "PROMOTION",
    "AD_IMAGE",
    "HOTEL_CALLOUT",
];

/// Link an existing asset to a Search ad group (e.g. `AD_IMAGE` for ad-group
/// level image extensions, `SITELINK`, `CALLOUT`, `STRUCTURED_SNIPPET`).
///
/// Returns a ChangePlan preview that must be confirmed via `confirm_and_apply`.
pub fn link_asset_to_ad_group(
    config: &Config,
    customer_id: &str,
    ad_group_id: &str,
    asset_id: &str,
    field_type: &str,
) -> Result<serde_json::Value> {
    check_blocked_operation("link_asset_to_ad_group", &config.safety)?;

    let ad_group_id = ad_group_id.trim();
    if ad_group_id.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "Ad group ID cannot be empty".to_string(),
        ));
    }

    let asset_id = asset_id.trim();
    if asset_id.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "Asset ID cannot be empty".to_string(),
        ));
    }

    let field_type = field_type.trim().to_uppercase();
    if !VALID_AD_GROUP_ASSET_FIELD_TYPES.contains(&field_type.as_str()) {
        return Err(McpGoogleAdsError::Validation(format!(
            "Invalid ad group asset field type '{}'. Must be one of: {}",
            field_type,
            VALID_AD_GROUP_ASSET_FIELD_TYPES.join(", ")
        )));
    }

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);

    let operation = json!({
        "adGroupAssetOperation": {
            "create": {
                "adGroup": format!("customers/{}/adGroups/{}", cid, ad_group_id),
                "asset": format!("customers/{}/assets/{}", cid, asset_id),
                "fieldType": field_type
            }
        }
    });

    let changes = json!({
        "ad_group_id": ad_group_id,
        "asset_id": asset_id,
        "field_type": field_type
    });

    let plan = ChangePlan::new(
        "link_asset_to_ad_group".to_string(),
        "ad_group_asset".to_string(),
        format!("{}~{}", ad_group_id, asset_id),
        cid,
        changes,
        false,
        vec![operation],
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// Link multiple existing assets to campaigns in one atomic `googleAds:mutate`
/// ChangePlan (up to 200 links per batch).
///
/// Returns a ChangePlan preview that must be confirmed via `confirm_and_apply`.
pub fn link_assets_to_campaign(
    config: &Config,
    customer_id: &str,
    links: &[CampaignAssetLinkInput],
) -> Result<serde_json::Value> {
    check_blocked_operation("link_assets_to_campaign", &config.safety)?;

    if links.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "links cannot be empty".to_string(),
        ));
    }

    if links.len() > MAX_BATCH_ASSET_LINKS {
        return Err(McpGoogleAdsError::Validation(format!(
            "Too many campaign asset links in a single batch ({}): maximum is {}. Split into smaller batches.",
            links.len(),
            MAX_BATCH_ASSET_LINKS
        )));
    }

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);
    let mut operations = Vec::with_capacity(links.len());
    let mut summaries = Vec::with_capacity(links.len());
    let mut seen: HashSet<(String, String, String)> = HashSet::with_capacity(links.len());

    for (idx, link) in links.iter().enumerate() {
        let campaign_id = link.campaign_id.trim();
        if campaign_id.is_empty() {
            return Err(McpGoogleAdsError::Validation(format!(
                "Link at index {} has an empty campaign_id",
                idx
            )));
        }

        let asset_id = link.asset_id.trim();
        if asset_id.is_empty() {
            return Err(McpGoogleAdsError::Validation(format!(
                "Link at index {} has an empty asset_id",
                idx
            )));
        }

        let field_type = link.field_type.trim().to_uppercase();
        if !VALID_CAMPAIGN_ASSET_FIELD_TYPES.contains(&field_type.as_str()) {
            return Err(McpGoogleAdsError::Validation(format!(
                "Link at index {} has invalid campaign asset field type '{}'. Must be one of: {}",
                idx,
                field_type,
                VALID_CAMPAIGN_ASSET_FIELD_TYPES.join(", ")
            )));
        }

        let key = (
            campaign_id.to_string(),
            asset_id.to_string(),
            field_type.clone(),
        );
        if !seen.insert(key) {
            return Err(McpGoogleAdsError::Validation(format!(
                "Duplicate campaign asset link at index {}: campaign_id='{}', asset_id='{}', field_type='{}'",
                idx, campaign_id, asset_id, field_type
            )));
        }

        operations.push(json!({
            "campaignAssetOperation": {
                "create": {
                    "campaign": format!("customers/{}/campaigns/{}", cid, campaign_id),
                    "asset": format!("customers/{}/assets/{}", cid, asset_id),
                    "fieldType": field_type
                }
            }
        }));
        summaries.push(json!({
            "campaign_id": campaign_id,
            "asset_id": asset_id,
            "field_type": field_type
        }));
    }

    let changes = json!({
        "count": operations.len(),
        "links": summaries
    });

    let plan = ChangePlan::new(
        "link_assets_to_campaign".to_string(),
        "campaign_asset".to_string(),
        format!("batch_{}", operations.len()),
        cid,
        changes,
        false,
        operations,
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// Link multiple existing assets to Search ad groups in one atomic
/// `googleAds:mutate` ChangePlan (up to 200 links per batch).
///
/// Returns a ChangePlan preview that must be confirmed via `confirm_and_apply`.
pub fn link_assets_to_ad_group(
    config: &Config,
    customer_id: &str,
    links: &[AdGroupAssetLinkInput],
) -> Result<serde_json::Value> {
    check_blocked_operation("link_assets_to_ad_group", &config.safety)?;

    if links.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "links cannot be empty".to_string(),
        ));
    }

    if links.len() > MAX_BATCH_ASSET_LINKS {
        return Err(McpGoogleAdsError::Validation(format!(
            "Too many ad group asset links in a single batch ({}): maximum is {}. Split into smaller batches.",
            links.len(),
            MAX_BATCH_ASSET_LINKS
        )));
    }

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);
    let mut operations = Vec::with_capacity(links.len());
    let mut summaries = Vec::with_capacity(links.len());
    let mut seen: HashSet<(String, String, String)> = HashSet::with_capacity(links.len());

    for (idx, link) in links.iter().enumerate() {
        let ad_group_id = link.ad_group_id.trim();
        if ad_group_id.is_empty() {
            return Err(McpGoogleAdsError::Validation(format!(
                "Link at index {} has an empty ad_group_id",
                idx
            )));
        }

        let asset_id = link.asset_id.trim();
        if asset_id.is_empty() {
            return Err(McpGoogleAdsError::Validation(format!(
                "Link at index {} has an empty asset_id",
                idx
            )));
        }

        let field_type = link.field_type.trim().to_uppercase();
        if !VALID_AD_GROUP_ASSET_FIELD_TYPES.contains(&field_type.as_str()) {
            return Err(McpGoogleAdsError::Validation(format!(
                "Link at index {} has invalid ad group asset field type '{}'. Must be one of: {}",
                idx,
                field_type,
                VALID_AD_GROUP_ASSET_FIELD_TYPES.join(", ")
            )));
        }

        let key = (
            ad_group_id.to_string(),
            asset_id.to_string(),
            field_type.clone(),
        );
        if !seen.insert(key) {
            return Err(McpGoogleAdsError::Validation(format!(
                "Duplicate ad group asset link at index {}: ad_group_id='{}', asset_id='{}', field_type='{}'",
                idx, ad_group_id, asset_id, field_type
            )));
        }

        operations.push(json!({
            "adGroupAssetOperation": {
                "create": {
                    "adGroup": format!("customers/{}/adGroups/{}", cid, ad_group_id),
                    "asset": format!("customers/{}/assets/{}", cid, asset_id),
                    "fieldType": field_type
                }
            }
        }));
        summaries.push(json!({
            "ad_group_id": ad_group_id,
            "asset_id": asset_id,
            "field_type": field_type
        }));
    }

    let changes = json!({
        "count": operations.len(),
        "links": summaries
    });

    let plan = ChangePlan::new(
        "link_assets_to_ad_group".to_string(),
        "ad_group_asset".to_string(),
        format!("batch_{}", operations.len()),
        cid,
        changes,
        false,
        operations,
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// Link multiple existing assets at the customer (account) level in one atomic
/// `googleAds:mutate` ChangePlan (up to 200 links per batch).
///
/// Emits `customerAssetOperation.create` entries with `asset` and `fieldType`.
/// Returns a ChangePlan preview that must be confirmed via `confirm_and_apply`.
pub fn link_assets_to_customer(
    config: &Config,
    customer_id: &str,
    links: &[CustomerAssetLinkInput],
) -> Result<serde_json::Value> {
    check_blocked_operation("link_assets_to_customer", &config.safety)?;

    if links.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "links cannot be empty".to_string(),
        ));
    }

    if links.len() > MAX_BATCH_ASSET_LINKS {
        return Err(McpGoogleAdsError::Validation(format!(
            "Too many customer asset links in a single batch ({}): maximum is {}. Split into smaller batches.",
            links.len(),
            MAX_BATCH_ASSET_LINKS
        )));
    }

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);
    let mut operations = Vec::with_capacity(links.len());
    let mut summaries = Vec::with_capacity(links.len());
    let mut seen: HashSet<(String, String)> = HashSet::with_capacity(links.len());

    for (idx, link) in links.iter().enumerate() {
        let asset_id = link.asset_id.trim();
        if asset_id.is_empty() || !asset_id.chars().all(|c| c.is_ascii_digit()) {
            return Err(McpGoogleAdsError::Validation(format!(
                "Link at index {} must have a numeric asset_id, got '{}'",
                idx, asset_id
            )));
        }

        let field_type = link.field_type.trim().to_uppercase();
        if !VALID_CUSTOMER_ASSET_FIELD_TYPES.contains(&field_type.as_str()) {
            return Err(McpGoogleAdsError::Validation(format!(
                "Link at index {} has invalid customer asset field type '{}'. Must be one of: {}",
                idx,
                field_type,
                VALID_CUSTOMER_ASSET_FIELD_TYPES.join(", ")
            )));
        }

        let key = (asset_id.to_string(), field_type.clone());
        if !seen.insert(key) {
            return Err(McpGoogleAdsError::Validation(format!(
                "Duplicate customer asset link at index {}: asset_id='{}', field_type='{}'",
                idx, asset_id, field_type
            )));
        }

        operations.push(json!({
            "customerAssetOperation": {
                "create": {
                    "asset": format!("customers/{}/assets/{}", cid, asset_id),
                    "fieldType": field_type
                }
            }
        }));
        summaries.push(json!({
            "asset_id": asset_id,
            "field_type": field_type
        }));
    }

    let changes = json!({
        "level": "CUSTOMER",
        "count": operations.len(),
        "links": summaries
    });

    let plan = ChangePlan::new(
        "link_assets_to_customer".to_string(),
        "customer_asset".to_string(),
        format!("batch_{}", operations.len()),
        cid,
        changes,
        false,
        operations,
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn test_upload_image_asset_success() {
        let config = Config::default();
        let result = upload_image_asset(&config, "123-456-7890", "Logo", "iVBORw0KGgoAAAANS");
        assert!(result.is_ok());
        let preview = result.ok().unwrap_or_default();
        assert_eq!(preview["operation"], "upload_image_asset");
    }

    #[test]
    fn test_upload_image_asset_empty_name() {
        let config = Config::default();
        let result = upload_image_asset(&config, "123-456-7890", "", "data");
        assert!(result.is_err());
    }

    #[test]
    fn test_upload_image_asset_empty_data() {
        let config = Config::default();
        let result = upload_image_asset(&config, "123-456-7890", "Logo", "");
        assert!(result.is_err());
    }

    #[test]
    fn test_upload_image_asset_blocked() {
        let mut config = Config::default();
        config.safety.blocked_operations = vec!["upload_image_asset".to_string()];
        let result = upload_image_asset(&config, "123-456-7890", "Logo", "data");
        assert!(result.is_err());
    }

    #[test]
    fn test_upload_text_asset_success() {
        let config = Config::default();
        let result = upload_text_asset(&config, "123-456-7890", "Headline Asset", "Buy Now");
        assert!(result.is_ok());
        let preview = result.ok().unwrap_or_default();
        assert_eq!(preview["operation"], "upload_text_asset");
    }

    #[test]
    fn test_upload_text_asset_empty_name() {
        let config = Config::default();
        let result = upload_text_asset(&config, "123-456-7890", "", "text");
        assert!(result.is_err());
    }

    #[test]
    fn test_upload_text_asset_empty_content() {
        let config = Config::default();
        let result = upload_text_asset(&config, "123-456-7890", "Name", "");
        assert!(result.is_err());
    }

    #[test]
    fn test_upload_text_asset_blocked() {
        let mut config = Config::default();
        config.safety.blocked_operations = vec!["upload_text_asset".to_string()];
        let result = upload_text_asset(&config, "123-456-7890", "Asset", "Some text");
        assert!(result.is_err());
        let err = result.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("blocked"));
    }

    #[test]
    fn test_link_asset_to_asset_group_success() {
        let config = Config::default();
        let result = link_asset_to_asset_group(
            &config,
            "123-456-7890",
            "6738426770",
            "404988595285",
            "MARKETING_IMAGE",
        );
        assert!(result.is_ok());
        let preview = result.ok().unwrap_or_default();
        assert_eq!(preview["operation"], "link_asset_to_asset_group");
        assert_eq!(preview["changes"]["field_type"], "MARKETING_IMAGE");
    }

    #[test]
    fn test_link_asset_to_asset_group_lowercase_field_type_is_normalized() {
        let config = Config::default();
        let result = link_asset_to_asset_group(
            &config,
            "123-456-7890",
            "123",
            "456",
            "square_marketing_image",
        );
        assert!(result.is_ok());
        let preview = result.ok().unwrap_or_default();
        assert_eq!(preview["changes"]["field_type"], "SQUARE_MARKETING_IMAGE");
    }

    #[test]
    fn test_link_asset_to_asset_group_invalid_field_type() {
        let config = Config::default();
        let result = link_asset_to_asset_group(&config, "123-456-7890", "123", "456", "SITELINK");
        assert!(result.is_err());
        let err = result.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("Invalid asset group field type"));
    }

    #[test]
    fn test_link_asset_to_asset_group_empty_ids() {
        let config = Config::default();
        assert!(link_asset_to_asset_group(&config, "123-456-7890", "", "456", "LOGO").is_err());
        assert!(link_asset_to_asset_group(&config, "123-456-7890", "123", "", "LOGO").is_err());
    }

    #[test]
    fn test_link_asset_to_asset_group_blocked() {
        let mut config = Config::default();
        config.safety.blocked_operations = vec!["link_asset_to_asset_group".to_string()];
        let result = link_asset_to_asset_group(&config, "123-456-7890", "123", "456", "LOGO");
        assert!(result.is_err());
        let err = result.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("blocked"));
    }

    #[test]
    fn test_link_asset_to_campaign_success() {
        let config = Config::default();
        let res = link_asset_to_campaign(&config, "123-456-7890", "111", "443105", "ad_image");
        let preview = res.expect("ok");

        assert_eq!(preview["operation"], "link_asset_to_campaign");
        assert_eq!(preview["entity_type"], "campaign_asset");
        assert_eq!(preview["changes"]["field_type"], "AD_IMAGE");

        let plan_id = preview["plan_id"].as_str().expect("plan_id present");
        let plan = crate::safety::preview::get_plan(plan_id).expect("plan stored");
        assert_eq!(
            plan.mutate_operations[0]["campaignAssetOperation"]["create"]["campaign"],
            "customers/1234567890/campaigns/111"
        );
        assert_eq!(
            plan.mutate_operations[0]["campaignAssetOperation"]["create"]["asset"],
            "customers/1234567890/assets/443105"
        );
        assert_eq!(
            plan.mutate_operations[0]["campaignAssetOperation"]["create"]["fieldType"],
            "AD_IMAGE"
        );
    }

    #[test]
    fn test_link_asset_to_campaign_validation_and_blocked() {
        let config = Config::default();
        assert!(link_asset_to_campaign(&config, "1234567890", "", "456", "AD_IMAGE").is_err());
        assert!(link_asset_to_campaign(&config, "1234567890", "123", "", "AD_IMAGE").is_err());
        assert!(
            link_asset_to_campaign(&config, "1234567890", "123", "456", "MARKETING_IMAGE").is_err()
        );

        let mut blocked = Config::default();
        blocked.safety.blocked_operations = vec!["link_asset_to_campaign".to_string()];
        let err = link_asset_to_campaign(&blocked, "1234567890", "123", "456", "AD_IMAGE")
            .expect_err("blocked operation must fail");
        assert!(err.to_string().contains("blocked"));
    }

    #[test]
    fn test_link_asset_to_ad_group_success() {
        let config = Config::default();
        let res = link_asset_to_ad_group(&config, "123-456-7890", "222", "443105", "AD_IMAGE");
        let preview = res.expect("ok");

        assert_eq!(preview["operation"], "link_asset_to_ad_group");
        assert_eq!(preview["entity_type"], "ad_group_asset");
        assert_eq!(preview["changes"]["field_type"], "AD_IMAGE");

        let plan_id = preview["plan_id"].as_str().expect("plan_id present");
        let plan = crate::safety::preview::get_plan(plan_id).expect("plan stored");
        assert_eq!(
            plan.mutate_operations[0]["adGroupAssetOperation"]["create"]["adGroup"],
            "customers/1234567890/adGroups/222"
        );
        assert_eq!(
            plan.mutate_operations[0]["adGroupAssetOperation"]["create"]["asset"],
            "customers/1234567890/assets/443105"
        );
        assert_eq!(
            plan.mutate_operations[0]["adGroupAssetOperation"]["create"]["fieldType"],
            "AD_IMAGE"
        );
    }

    #[test]
    fn test_link_asset_to_ad_group_validation_and_blocked() {
        let config = Config::default();
        assert!(link_asset_to_ad_group(&config, "1234567890", "", "456", "AD_IMAGE").is_err());
        assert!(link_asset_to_ad_group(&config, "1234567890", "123", "", "AD_IMAGE").is_err());
        assert!(
            link_asset_to_ad_group(&config, "1234567890", "123", "456", "BUSINESS_LOGO").is_err()
        );

        let mut blocked = Config::default();
        blocked.safety.blocked_operations = vec!["link_asset_to_ad_group".to_string()];
        let err = link_asset_to_ad_group(&blocked, "1234567890", "123", "456", "AD_IMAGE")
            .expect_err("blocked operation must fail");
        assert!(err.to_string().contains("blocked"));
    }

    fn write_temp_file(ext: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "mcp_google_ads_test_{}_{}.{}",
            std::process::id(),
            uuid::Uuid::new_v4(),
            ext
        ));
        fs::write(&path, bytes).expect("write temp test file");
        path
    }

    #[test]
    fn test_encode_base64_rfc4648_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foob"), "Zm9vYg==");
        assert_eq!(encode_base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn test_detect_image_mime_type() {
        assert_eq!(
            detect_image_mime_type(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(
            detect_image_mime_type(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00]),
            Some("image/png")
        );
        assert_eq!(detect_image_mime_type(b"GIF87a..."), Some("image/gif"));
        assert_eq!(detect_image_mime_type(b"GIF89a..."), Some("image/gif"));
        assert_eq!(detect_image_mime_type(b"RIFF....WEBP"), None);
        assert_eq!(detect_image_mime_type(b"SECRET_TOKEN=123"), None);
        assert_eq!(detect_image_mime_type(&[0xFF, 0xD8]), None);
    }

    #[test]
    fn test_upload_image_asset_from_file_path_success() {
        let jpg_bytes = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46];
        let path = write_temp_file("jpg", &jpg_bytes);
        let path_str = path.to_string_lossy().to_string();

        let config = Config::default();
        let preview = upload_image_asset_from_input(
            &config,
            "123-456-7890",
            "01_Machine_1x1",
            None,
            Some(&path_str),
        )
        .expect("file_path upload succeeds");

        let _ = fs::remove_file(&path);

        assert_eq!(preview["operation"], "upload_image_asset");
        assert_eq!(preview["changes"]["source"], "file_path");
        assert_eq!(preview["changes"]["mime_type"], "image/jpeg");
        assert_eq!(preview["changes"]["raw_size_bytes"], jpg_bytes.len());
        assert_eq!(preview["changes"]["file_path"], path_str);

        let expected_b64 = encode_base64(&jpg_bytes);
        assert!(!preview.to_string().contains(&expected_b64));

        let plan_id = preview["plan_id"].as_str().expect("plan_id present");
        let plan = crate::safety::preview::get_plan(plan_id).expect("plan stored");
        assert_eq!(
            plan.mutate_operations[0]["assetOperation"]["create"]["imageAsset"]["data"],
            expected_b64
        );
        crate::safety::preview::remove_plan(plan_id);
    }

    #[test]
    fn test_upload_image_asset_from_input_validation() {
        let config = Config::default();

        // Neither provided
        let err = upload_image_asset_from_input(&config, "1234567890", "Img", None, None)
            .expect_err("neither source must fail");
        let msg = err.to_string();
        assert!(msg.contains("image_data_base64"));

        // Both provided
        let err = upload_image_asset_from_input(
            &config,
            "1234567890",
            "Img",
            Some("abc"),
            Some("/tmp/a.jpg"),
        )
        .expect_err("both sources must fail");
        let msg = err.to_string();
        assert!(msg.contains("not both"));

        // Non-existent path
        let err = upload_image_asset_from_input(
            &config,
            "1234567890",
            "Img",
            None,
            Some("/nonexistent/mcp_google_ads_missing_file.jpg"),
        )
        .expect_err("missing file must fail");
        let msg = err.to_string();
        assert!(msg.contains("Cannot access image file"));

        // Directory path
        let dir_str = std::env::temp_dir().to_string_lossy().to_string();
        let err = upload_image_asset_from_input(&config, "1234567890", "Img", None, Some(&dir_str))
            .expect_err("directory must fail");
        let msg = err.to_string();
        assert!(msg.contains("not a regular file"));

        // Empty file
        let empty_path = write_temp_file("jpg", &[]);
        let empty_str = empty_path.to_string_lossy().to_string();
        let err =
            upload_image_asset_from_input(&config, "1234567890", "Img", None, Some(&empty_str))
                .expect_err("empty file must fail");
        let _ = fs::remove_file(&empty_path);
        let msg = err.to_string();
        assert!(msg.contains("is empty"));

        // Unsupported format (e.g. text file)
        let txt_path = write_temp_file("txt", b"GOOGLE_ADS_SECRET=do_not_upload");
        let txt_str = txt_path.to_string_lossy().to_string();
        let err = upload_image_asset_from_input(&config, "1234567890", "Img", None, Some(&txt_str))
            .expect_err("text file must be rejected");
        let _ = fs::remove_file(&txt_path);
        let msg = err.to_string();
        assert!(msg.contains("not a supported image format"));

        // Oversized file (> 5120 KB)
        let mut oversized = vec![0u8; MAX_IMAGE_ASSET_BYTES + 1];
        oversized[0] = 0xFF;
        oversized[1] = 0xD8;
        oversized[2] = 0xFF;
        let big_path = write_temp_file("jpg", &oversized);
        let big_str = big_path.to_string_lossy().to_string();
        let err = upload_image_asset_from_input(&config, "1234567890", "Img", None, Some(&big_str))
            .expect_err("oversized file must fail");
        let _ = fs::remove_file(&big_path);
        let msg = err.to_string();
        assert!(msg.contains("5120 KB"));
    }

    #[test]
    fn test_upload_image_assets_batch_success_and_validation() {
        let jpg_bytes = [0xFF, 0xD8, 0xFF, 0xE0, 0x11, 0x22];
        let png_bytes = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x33];
        let jpg_path = write_temp_file("jpg", &jpg_bytes);
        let png_path = write_temp_file("png", &png_bytes);
        let jpg_str = jpg_path.to_string_lossy().to_string();
        let png_str = png_path.to_string_lossy().to_string();

        let config = Config::default();
        let items = vec![
            ImageAssetInput {
                asset_name: "01_Expo_1x1".to_string(),
                file_path: Some(jpg_str),
                image_data_base64: None,
            },
            ImageAssetInput {
                asset_name: "02_Expo_191x1".to_string(),
                file_path: Some(png_str),
                image_data_base64: None,
            },
            ImageAssetInput {
                asset_name: "03_Inline".to_string(),
                file_path: None,
                image_data_base64: Some("iVBORw0KGgoAAAANS".to_string()),
            },
        ];

        let preview = upload_image_assets(&config, "123-456-7890", &items)
            .expect("batch image upload succeeds");
        let _ = fs::remove_file(&jpg_path);
        let _ = fs::remove_file(&png_path);

        assert_eq!(preview["operation"], "upload_image_assets");
        assert_eq!(preview["changes"]["count"], 3);
        let plan_id = preview["plan_id"].as_str().expect("plan_id");
        let plan = crate::safety::preview::get_plan(plan_id).expect("plan stored");
        assert_eq!(plan.mutate_operations.len(), 3);
        assert_eq!(
            plan.mutate_operations[0]["assetOperation"]["create"]["imageAsset"]["data"],
            encode_base64(&jpg_bytes)
        );
        assert_eq!(
            plan.mutate_operations[1]["assetOperation"]["create"]["imageAsset"]["data"],
            encode_base64(&png_bytes)
        );
        assert_eq!(
            plan.mutate_operations[2]["assetOperation"]["create"]["imageAsset"]["data"],
            "iVBORw0KGgoAAAANS"
        );
        crate::safety::preview::remove_plan(plan_id);

        // Empty batch rejected
        assert!(upload_image_assets(&config, "1234567890", &[]).is_err());

        // Over MAX_BATCH_IMAGE_ASSETS rejected
        let too_many: Vec<ImageAssetInput> = (0..=MAX_BATCH_IMAGE_ASSETS)
            .map(|i| ImageAssetInput {
                asset_name: format!("img_{i}"),
                file_path: None,
                image_data_base64: Some("Zm9v".to_string()),
            })
            .collect();
        let err = upload_image_assets(&config, "1234567890", &too_many)
            .expect_err("over max batch count must fail");
        let msg = err.to_string();
        assert!(msg.contains("Too many images"));

        // Blocked operation
        let mut blocked = Config::default();
        blocked.safety.blocked_operations = vec!["upload_image_assets".to_string()];
        let err = upload_image_assets(&blocked, "1234567890", &too_many[..1])
            .expect_err("blocked batch upload must fail");
        let msg = err.to_string();
        assert!(msg.contains("blocked"));
    }

    #[test]
    fn test_link_assets_to_campaign_batch_success_and_validation() {
        let config = Config::default();
        let links = vec![
            CampaignAssetLinkInput {
                campaign_id: "111".to_string(),
                asset_id: "443105".to_string(),
                field_type: "ad_image".to_string(),
            },
            CampaignAssetLinkInput {
                campaign_id: "222".to_string(),
                asset_id: "443106".to_string(),
                field_type: "AD_IMAGE".to_string(),
            },
        ];

        let preview = link_assets_to_campaign(&config, "123-456-7890", &links)
            .expect("batch campaign link succeeds");
        assert_eq!(preview["operation"], "link_assets_to_campaign");
        assert_eq!(preview["changes"]["count"], 2);

        let plan_id = preview["plan_id"].as_str().expect("plan_id");
        let plan = crate::safety::preview::get_plan(plan_id).expect("plan stored");
        assert_eq!(plan.mutate_operations.len(), 2);
        assert_eq!(
            plan.mutate_operations[0]["campaignAssetOperation"]["create"]["campaign"],
            "customers/1234567890/campaigns/111"
        );
        assert_eq!(
            plan.mutate_operations[1]["campaignAssetOperation"]["create"]["asset"],
            "customers/1234567890/assets/443106"
        );
        crate::safety::preview::remove_plan(plan_id);

        // Duplicate rejected
        let dup = vec![links[0].clone(), links[0].clone()];
        let err = link_assets_to_campaign(&config, "1234567890", &dup)
            .expect_err("duplicate link must fail");
        let msg = err.to_string();
        assert!(msg.contains("Duplicate"));

        // Empty rejected
        assert!(link_assets_to_campaign(&config, "1234567890", &[]).is_err());

        // Blocked
        let mut blocked = Config::default();
        blocked.safety.blocked_operations = vec!["link_assets_to_campaign".to_string()];
        let err = link_assets_to_campaign(&blocked, "1234567890", &links)
            .expect_err("blocked batch campaign link must fail");
        let msg = err.to_string();
        assert!(msg.contains("blocked"));
    }

    #[test]
    fn test_link_assets_to_ad_group_batch_success_and_validation() {
        let config = Config::default();
        let links = vec![
            AdGroupAssetLinkInput {
                ad_group_id: "333".to_string(),
                asset_id: "443105".to_string(),
                field_type: "ad_image".to_string(),
            },
            AdGroupAssetLinkInput {
                ad_group_id: "444".to_string(),
                asset_id: "443106".to_string(),
                field_type: "AD_IMAGE".to_string(),
            },
        ];

        let preview = link_assets_to_ad_group(&config, "123-456-7890", &links)
            .expect("batch ad group link succeeds");
        assert_eq!(preview["operation"], "link_assets_to_ad_group");
        assert_eq!(preview["changes"]["count"], 2);

        let plan_id = preview["plan_id"].as_str().expect("plan_id");
        let plan = crate::safety::preview::get_plan(plan_id).expect("plan stored");
        assert_eq!(plan.mutate_operations.len(), 2);
        assert_eq!(
            plan.mutate_operations[0]["adGroupAssetOperation"]["create"]["adGroup"],
            "customers/1234567890/adGroups/333"
        );
        assert_eq!(
            plan.mutate_operations[1]["adGroupAssetOperation"]["create"]["asset"],
            "customers/1234567890/assets/443106"
        );
        crate::safety::preview::remove_plan(plan_id);

        // Duplicate rejected
        let dup = vec![links[0].clone(), links[0].clone()];
        let err = link_assets_to_ad_group(&config, "1234567890", &dup)
            .expect_err("duplicate link must fail");
        let msg = err.to_string();
        assert!(msg.contains("Duplicate"));

        // Invalid field type rejected
        let bad_ft = vec![AdGroupAssetLinkInput {
            ad_group_id: "333".to_string(),
            asset_id: "443105".to_string(),
            field_type: "BUSINESS_LOGO".to_string(),
        }];
        assert!(link_assets_to_ad_group(&config, "1234567890", &bad_ft).is_err());

        // Empty rejected
        assert!(link_assets_to_ad_group(&config, "1234567890", &[]).is_err());

        // Blocked
        let mut blocked = Config::default();
        blocked.safety.blocked_operations = vec!["link_assets_to_ad_group".to_string()];
        let err = link_assets_to_ad_group(&blocked, "1234567890", &links)
            .expect_err("blocked batch ad group link must fail");
        let msg = err.to_string();
        assert!(msg.contains("blocked"));
    }

    #[test]
    fn test_link_assets_to_customer_success_and_validation() {
        let config = Config::default();
        let links = vec![
            CustomerAssetLinkInput {
                asset_id: "555001".to_string(),
                field_type: "sitelink".to_string(),
            },
            CustomerAssetLinkInput {
                asset_id: "555002".to_string(),
                field_type: "BUSINESS_NAME".to_string(),
            },
            CustomerAssetLinkInput {
                asset_id: "555003".to_string(),
                field_type: "BUSINESS_LOGO".to_string(),
            },
        ];

        let preview = link_assets_to_customer(&config, "123-456-7890", &links)
            .expect("batch customer link succeeds");
        assert_eq!(preview["operation"], "link_assets_to_customer");
        assert_eq!(preview["entity_type"], "customer_asset");
        assert_eq!(preview["changes"]["level"], "CUSTOMER");
        assert_eq!(preview["changes"]["count"], 3);

        let plan_id = preview["plan_id"].as_str().expect("plan_id");
        let plan = crate::safety::preview::get_plan(plan_id).expect("plan stored");
        assert_eq!(plan.mutate_operations.len(), 3);
        assert_eq!(
            plan.mutate_operations[0]["customerAssetOperation"]["create"]["asset"],
            "customers/1234567890/assets/555001"
        );
        assert_eq!(
            plan.mutate_operations[0]["customerAssetOperation"]["create"]["fieldType"],
            "SITELINK"
        );
        assert_eq!(
            plan.mutate_operations[1]["customerAssetOperation"]["create"]["fieldType"],
            "BUSINESS_NAME"
        );
        crate::safety::preview::remove_plan(plan_id);

        // Duplicate rejected
        let dup = vec![links[0].clone(), links[0].clone()];
        let err = link_assets_to_customer(&config, "1234567890", &dup)
            .expect_err("duplicate customer link must fail");
        let msg = err.to_string();
        assert!(msg.contains("Duplicate"));

        // Non-numeric asset_id rejected
        let bad_id = vec![CustomerAssetLinkInput {
            asset_id: "not_a_number".to_string(),
            field_type: "SITELINK".to_string(),
        }];
        assert!(link_assets_to_customer(&config, "1234567890", &bad_id).is_err());

        // Unsupported field type rejected
        let bad_ft = vec![CustomerAssetLinkInput {
            asset_id: "555001".to_string(),
            field_type: "HEADLINE".to_string(),
        }];
        assert!(link_assets_to_customer(&config, "1234567890", &bad_ft).is_err());

        // Empty rejected
        assert!(link_assets_to_customer(&config, "1234567890", &[]).is_err());

        // Blocked
        let mut blocked = Config::default();
        blocked.safety.blocked_operations = vec!["link_assets_to_customer".to_string()];
        let err = link_assets_to_customer(&blocked, "1234567890", &links)
            .expect_err("blocked customer link must fail");
        let msg = err.to_string();
        assert!(msg.contains("blocked"));
    }
}
