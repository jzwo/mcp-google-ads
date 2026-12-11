use std::collections::HashSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::config::Config;
use crate::error::{McpGoogleAdsError, Result};
use crate::safety::guards::{
    check_blocked_operation, validate_sitelink_description, validate_sitelink_text,
};
use crate::safety::preview::{store_plan, ChangePlan};

/// Maximum number of extension removal operations in a single batch plan.
pub const MAX_BATCH_EXTENSION_REMOVALS: usize = 200;

/// Single ad-group-level asset removal target for `remove_ad_group_extensions`.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AdGroupExtensionRemoveInput {
    /// Numeric ad group ID.
    pub ad_group_id: String,
    /// Numeric asset ID.
    pub asset_id: String,
    /// Asset field type (e.g. `SITELINK`, `CALLOUT`, `STRUCTURED_SNIPPET`, `AD_IMAGE`).
    pub field_type: String,
}

/// Input for a sitelink extension.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct SitelinkInput {
    pub link_text: String,
    pub final_url: String,
    pub description1: String,
    pub description2: String,
}

/// Draft sitelink extensions for a campaign.
///
/// Creates sitelink assets and links them to the campaign.
/// Warns if fewer than 2 sitelinks are provided (Google recommends at least 2).
pub fn draft_sitelinks(
    config: &Config,
    customer_id: &str,
    campaign_id: &str,
    sitelinks: Vec<SitelinkInput>,
) -> Result<serde_json::Value> {
    check_blocked_operation("draft_sitelinks", &config.safety)?;

    if sitelinks.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "At least one sitelink is required".to_string(),
        ));
    }

    // Validate all sitelinks
    for sl in &sitelinks {
        validate_sitelink_text(&sl.link_text)?;
        validate_sitelink_description(&sl.description1)?;
        validate_sitelink_description(&sl.description2)?;
    }

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);
    let campaign_resource = format!("customers/{}/campaigns/{}", cid, campaign_id);
    let mut operations: Vec<serde_json::Value> = Vec::new();

    // Create sitelink assets with temporary resource IDs starting at -100
    for (i, sl) in sitelinks.iter().enumerate() {
        let temp_id = -(100 + i as i64);
        let asset_resource = format!("customers/{}/assets/{}", cid, temp_id);

        // Create the asset
        operations.push(json!({
            "assetOperation": {
                "create": {
                    "resourceName": asset_resource,
                    "sitelinkAsset": {
                        "linkText": sl.link_text,
                        "description1": sl.description1,
                        "description2": sl.description2
                    },
                    "finalUrls": [sl.final_url]
                }
            }
        }));

        // Link asset to campaign
        operations.push(json!({
            "campaignAssetOperation": {
                "create": {
                    "campaign": campaign_resource,
                    "asset": asset_resource,
                    "fieldType": "SITELINK"
                }
            }
        }));
    }

    let mut warnings: Vec<String> = Vec::new();
    if sitelinks.len() < 2 {
        warnings.push("Google recommends at least 2 sitelinks for best performance".to_string());
    }

    let sitelink_summary: Vec<serde_json::Value> = sitelinks
        .iter()
        .map(|sl| {
            json!({
                "link_text": sl.link_text,
                "final_url": sl.final_url,
                "description1": sl.description1,
                "description2": sl.description2
            })
        })
        .collect();

    let mut changes = json!({
        "campaign_id": campaign_id,
        "sitelinks": sitelink_summary
    });

    if !warnings.is_empty() {
        changes
            .as_object_mut()
            .map(|o| o.insert("warnings".to_string(), json!(warnings)));
    }

    let plan = ChangePlan::new(
        "draft_sitelinks".to_string(),
        "sitelink".to_string(),
        campaign_id.to_string(),
        cid,
        changes,
        false,
        operations,
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// Create callout extensions for a campaign.
///
/// Each callout text must be max 25 characters.
pub fn create_callouts(
    config: &Config,
    customer_id: &str,
    campaign_id: &str,
    callouts: Vec<String>,
) -> Result<serde_json::Value> {
    check_blocked_operation("create_callouts", &config.safety)?;

    if callouts.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "At least one callout is required".to_string(),
        ));
    }

    // Validate callout lengths (same limit as sitelink text: 25 chars)
    for callout in &callouts {
        validate_sitelink_text(callout)?;
    }

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);
    let campaign_resource = format!("customers/{}/campaigns/{}", cid, campaign_id);
    let mut operations: Vec<serde_json::Value> = Vec::new();

    for (i, callout) in callouts.iter().enumerate() {
        let temp_id = -(200 + i as i64);
        let asset_resource = format!("customers/{}/assets/{}", cid, temp_id);

        // Create callout asset
        operations.push(json!({
            "assetOperation": {
                "create": {
                    "resourceName": asset_resource,
                    "calloutAsset": {
                        "calloutText": callout
                    }
                }
            }
        }));

        // Link to campaign
        operations.push(json!({
            "campaignAssetOperation": {
                "create": {
                    "campaign": campaign_resource,
                    "asset": asset_resource,
                    "fieldType": "CALLOUT"
                }
            }
        }));
    }

    let changes = json!({
        "campaign_id": campaign_id,
        "callouts": callouts
    });

    let plan = ChangePlan::new(
        "create_callouts".to_string(),
        "callout".to_string(),
        campaign_id.to_string(),
        cid,
        changes,
        false,
        operations,
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// Structured snippet headers known to be accepted, by language.
///
/// The set is **language-specific**, and Google accepts the header in the
/// account's own language — the reference accounts in this MCC run on
/// `Serviços`, not `Service catalog`. It is also not a clean translation of the
/// English list: `Neighborhoods` is accepted while its literal Portuguese form
/// `Bairros` is not, and accents are significant (`Servicos` is rejected,
/// `Serviços` is not).
///
/// Because of that, this list is **guidance, not a gate** — a header outside it
/// is still sent, and Google validates it. Verified against the live API.
const KNOWN_SNIPPET_HEADERS: &[&str] = &[
    // English
    "Amenities",
    "Brands",
    "Courses",
    "Degree programs",
    "Destinations",
    "Featured hotels",
    "Insurance coverage",
    "Models",
    "Neighborhoods",
    "Service catalog",
    "Shows",
    "Styles",
    "Types",
    // Portuguese (pt-BR)
    "Comodidades",
    "Marcas",
    "Cursos",
    "Programas de graduação",
    "Destinos",
    "Hotéis em destaque",
    "Cobertura de seguro",
    "Modelos",
    "Serviços",
    "Shows",
    "Estilos",
    "Tipos",
];

/// Create structured snippet extensions for a campaign.
///
/// The header must be one of Google's predefined types **in the account's
/// language**. Unrecognized headers are not rejected here — they are passed to
/// Google, which is the authority. When the header is not in
/// [`KNOWN_SNIPPET_HEADERS`], the preview carries a `header_note` so the caller
/// can catch a typo before applying.
///
/// Google rejects a bad header with `stringFormatError: INVALID_FORMAT` and
/// does not say which headers are valid, so the note is the useful signal.
pub fn create_structured_snippets(
    config: &Config,
    customer_id: &str,
    campaign_id: &str,
    header: &str,
    values: Vec<String>,
) -> Result<serde_json::Value> {
    check_blocked_operation("create_structured_snippets", &config.safety)?;

    if header.trim().is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "A structured snippet header is required".to_string(),
        ));
    }

    if values.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "At least one value is required for structured snippets".to_string(),
        ));
    }

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);
    let campaign_resource = format!("customers/{}/campaigns/{}", cid, campaign_id);
    let mut operations: Vec<serde_json::Value> = Vec::new();

    let temp_id: i64 = -300;
    let asset_resource = format!("customers/{}/assets/{}", cid, temp_id);

    // Create structured snippet asset
    operations.push(json!({
        "assetOperation": {
            "create": {
                "resourceName": asset_resource,
                "structuredSnippetAsset": {
                    "header": header,
                    "values": values
                }
            }
        }
    }));

    // Link to campaign
    operations.push(json!({
        "campaignAssetOperation": {
            "create": {
                "campaign": campaign_resource,
                "asset": asset_resource,
                "fieldType": "STRUCTURED_SNIPPET"
            }
        }
    }));

    let mut changes = json!({
        "campaign_id": campaign_id,
        "header": header,
        "values": values
    });

    if !KNOWN_SNIPPET_HEADERS.contains(&header) {
        changes["header_note"] = json!(format!(
            "'{}' is not in the list of headers known to this server. Headers are \
             language-specific and must match the account's language exactly, \
             accents included. Google will validate it and rejects a bad header \
             with 'stringFormatError: INVALID_FORMAT' without naming the valid \
             ones. Known-good values: {}",
            header,
            KNOWN_SNIPPET_HEADERS.join(", ")
        ));
    }

    let plan = ChangePlan::new(
        "create_structured_snippets".to_string(),
        "structured_snippet".to_string(),
        campaign_id.to_string(),
        cid,
        changes,
        false,
        operations,
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// Remove a campaign asset (extension) by campaign ID, asset ID, and field type.
///
/// This is a destructive operation and requires double confirmation.
pub fn remove_extension(
    config: &Config,
    customer_id: &str,
    campaign_id: &str,
    asset_id: &str,
    field_type: &str,
) -> Result<serde_json::Value> {
    check_blocked_operation("remove_extension", &config.safety)?;

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);
    let resource_name = format!(
        "customers/{}/campaignAssets/{}~{}~{}",
        cid, campaign_id, asset_id, field_type
    );

    let operations = vec![json!({
        "campaignAssetOperation": {
            "remove": resource_name
        }
    })];

    let changes = json!({
        "campaign_id": campaign_id,
        "asset_id": asset_id,
        "field_type": field_type,
        "warning": "This action is destructive and cannot be undone"
    });

    let plan = ChangePlan::new(
        "remove_extension".to_string(),
        "campaign_asset".to_string(),
        format!("{}~{}", campaign_id, asset_id),
        cid,
        changes,
        true,
        operations,
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// Remove a customer-level (account-level) asset (extension) by asset ID and field type.
///
/// Addresses `customers/{cid}/customerAssets/{asset_id}~{field_type}` via
/// `customerAssetOperation.remove`. This is a destructive operation and
/// requires double confirmation.
pub fn remove_customer_extension(
    config: &Config,
    customer_id: &str,
    asset_id: &str,
    field_type: &str,
) -> Result<serde_json::Value> {
    check_blocked_operation("remove_customer_extension", &config.safety)?;

    let asset_id = asset_id.trim();
    if asset_id.is_empty() || !asset_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(McpGoogleAdsError::Validation(format!(
            "asset_id must be a numeric Google Ads asset ID, got '{}'",
            asset_id
        )));
    }

    let field_type = field_type.trim().to_uppercase();
    let valid_chars = field_type
        .chars()
        .all(|c| c.is_ascii_uppercase() || c == '_');
    if field_type.is_empty() || !valid_chars {
        return Err(McpGoogleAdsError::Validation(format!(
            "Invalid field_type '{}'. Expected a SCREAMING_SNAKE_CASE asset field type \
             (e.g. SITELINK, CALLOUT, STRUCTURED_SNIPPET, AD_IMAGE)",
            field_type
        )));
    }

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);
    let resource_name = format!(
        "customers/{}/customerAssets/{}~{}",
        cid, asset_id, field_type
    );

    let operations = vec![json!({
        "customerAssetOperation": {
            "remove": resource_name
        }
    })];

    let changes = json!({
        "level": "CUSTOMER",
        "asset_id": asset_id,
        "field_type": field_type,
        "resource_name": resource_name,
        "warning": "This action is destructive and cannot be undone"
    });

    let plan = ChangePlan::new(
        "remove_customer_extension".to_string(),
        "customer_asset".to_string(),
        format!("{}~{}", asset_id, field_type),
        cid,
        changes,
        true,
        operations,
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

fn validate_extension_field_type(raw: &str) -> Result<String> {
    let field_type = raw.trim().to_uppercase();
    let valid_chars = field_type
        .chars()
        .all(|c| c.is_ascii_uppercase() || c == '_');
    if field_type.is_empty() || !valid_chars {
        return Err(McpGoogleAdsError::Validation(format!(
            "Invalid field_type '{}'. Expected a SCREAMING_SNAKE_CASE asset field type \
             (e.g. SITELINK, CALLOUT, STRUCTURED_SNIPPET, AD_IMAGE)",
            field_type
        )));
    }
    Ok(field_type)
}

/// Remove an ad-group-level asset (extension) by ad group ID, asset ID, and field type.
///
/// Addresses `customers/{cid}/adGroupAssets/{ad_group_id}~{asset_id}~{field_type}`
/// via `adGroupAssetOperation.remove`. This is a destructive operation and
/// requires double confirmation.
pub fn remove_ad_group_extension(
    config: &Config,
    customer_id: &str,
    ad_group_id: &str,
    asset_id: &str,
    field_type: &str,
) -> Result<serde_json::Value> {
    check_blocked_operation("remove_ad_group_extension", &config.safety)?;

    let ad_group_id = ad_group_id.trim();
    if ad_group_id.is_empty() || !ad_group_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(McpGoogleAdsError::Validation(format!(
            "ad_group_id must be a numeric Google Ads ad group ID, got '{}'",
            ad_group_id
        )));
    }

    let asset_id = asset_id.trim();
    if asset_id.is_empty() || !asset_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(McpGoogleAdsError::Validation(format!(
            "asset_id must be a numeric Google Ads asset ID, got '{}'",
            asset_id
        )));
    }

    let field_type = validate_extension_field_type(field_type)?;
    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);
    let resource_name = format!(
        "customers/{}/adGroupAssets/{}~{}~{}",
        cid, ad_group_id, asset_id, field_type
    );

    let operations = vec![json!({
        "adGroupAssetOperation": {
            "remove": resource_name
        }
    })];

    let changes = json!({
        "level": "AD_GROUP",
        "ad_group_id": ad_group_id,
        "asset_id": asset_id,
        "field_type": field_type,
        "resource_name": resource_name,
        "warning": "This action is destructive and cannot be undone"
    });

    let plan = ChangePlan::new(
        "remove_ad_group_extension".to_string(),
        "ad_group_asset".to_string(),
        format!("{}~{}~{}", ad_group_id, asset_id, field_type),
        cid,
        changes,
        true,
        operations,
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// Batch-remove 1 to 200 ad-group-level assets (extensions) in one atomic
/// `adGroupAssetOperation.remove` ChangePlan.
///
/// This is a destructive operation and requires double confirmation.
pub fn remove_ad_group_extensions(
    config: &Config,
    customer_id: &str,
    links: &[AdGroupExtensionRemoveInput],
) -> Result<serde_json::Value> {
    check_blocked_operation("remove_ad_group_extensions", &config.safety)?;

    if links.is_empty() {
        return Err(McpGoogleAdsError::Validation(
            "links cannot be empty".to_string(),
        ));
    }

    if links.len() > MAX_BATCH_EXTENSION_REMOVALS {
        return Err(McpGoogleAdsError::Validation(format!(
            "Too many ad group extension removals in a single batch ({}): maximum is {}. Split into smaller batches.",
            links.len(),
            MAX_BATCH_EXTENSION_REMOVALS
        )));
    }

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);
    let mut operations = Vec::with_capacity(links.len());
    let mut summaries = Vec::with_capacity(links.len());
    let mut seen: HashSet<(String, String, String)> = HashSet::with_capacity(links.len());

    for (idx, link) in links.iter().enumerate() {
        let ad_group_id = link.ad_group_id.trim();
        if ad_group_id.is_empty() || !ad_group_id.chars().all(|c| c.is_ascii_digit()) {
            return Err(McpGoogleAdsError::Validation(format!(
                "Link at index {} must have a numeric ad_group_id, got '{}'",
                idx, ad_group_id
            )));
        }

        let asset_id = link.asset_id.trim();
        if asset_id.is_empty() || !asset_id.chars().all(|c| c.is_ascii_digit()) {
            return Err(McpGoogleAdsError::Validation(format!(
                "Link at index {} must have a numeric asset_id, got '{}'",
                idx, asset_id
            )));
        }

        let field_type = validate_extension_field_type(&link.field_type).map_err(|e| {
            McpGoogleAdsError::Validation(format!("Link at index {}: {}", idx, e))
        })?;

        let key = (
            ad_group_id.to_string(),
            asset_id.to_string(),
            field_type.clone(),
        );
        if !seen.insert(key) {
            return Err(McpGoogleAdsError::Validation(format!(
                "Duplicate ad group extension removal at index {}: ad_group_id='{}', asset_id='{}', field_type='{}'",
                idx, ad_group_id, asset_id, field_type
            )));
        }

        let resource_name = format!(
            "customers/{}/adGroupAssets/{}~{}~{}",
            cid, ad_group_id, asset_id, field_type
        );
        operations.push(json!({
            "adGroupAssetOperation": {
                "remove": resource_name
            }
        }));
        summaries.push(json!({
            "ad_group_id": ad_group_id,
            "asset_id": asset_id,
            "field_type": field_type,
            "resource_name": resource_name
        }));
    }

    let changes = json!({
        "level": "AD_GROUP",
        "count": operations.len(),
        "removals": summaries,
        "warning": "This action is destructive and cannot be undone"
    });

    let plan = ChangePlan::new(
        "remove_ad_group_extensions".to_string(),
        "ad_group_asset".to_string(),
        format!("batch_{}", operations.len()),
        cid,
        changes,
        true,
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
    fn test_draft_sitelinks_empty() {
        let config = Config::default();
        let result = draft_sitelinks(&config, "123-456-7890", "555", vec![]);
        assert!(result.is_err());
    }

    #[test]
    fn test_draft_sitelinks_text_too_long() {
        let config = Config::default();
        let result = draft_sitelinks(
            &config,
            "123-456-7890",
            "555",
            vec![SitelinkInput {
                link_text: "A".repeat(26),
                final_url: "https://example.com".to_string(),
                description1: "Desc 1".to_string(),
                description2: "Desc 2".to_string(),
            }],
        );
        assert!(result.is_err());
        let err = result.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("25 character limit"));
    }

    #[test]
    fn test_draft_sitelinks_description_too_long() {
        let config = Config::default();
        let result = draft_sitelinks(
            &config,
            "123-456-7890",
            "555",
            vec![SitelinkInput {
                link_text: "Link".to_string(),
                final_url: "https://example.com".to_string(),
                description1: "A".repeat(36),
                description2: "Desc 2".to_string(),
            }],
        );
        assert!(result.is_err());
        let err = result.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("35 character limit"));
    }

    #[test]
    fn test_draft_sitelinks_warns_fewer_than_two() {
        let config = Config::default();
        let result = draft_sitelinks(
            &config,
            "123-456-7890",
            "555",
            vec![SitelinkInput {
                link_text: "Link 1".to_string(),
                final_url: "https://example.com".to_string(),
                description1: "Desc 1".to_string(),
                description2: "Desc 2".to_string(),
            }],
        );
        assert!(result.is_ok());
        let preview = result.ok().unwrap_or_default();
        let warnings = preview["changes"]["warnings"].as_array();
        assert!(warnings.is_some());
        assert!(!warnings.map(|w| w.is_empty()).unwrap_or(true));
    }

    #[test]
    fn test_draft_sitelinks_success() {
        let config = Config::default();
        let result = draft_sitelinks(
            &config,
            "123-456-7890",
            "555",
            vec![
                SitelinkInput {
                    link_text: "About Us".to_string(),
                    final_url: "https://example.com/about".to_string(),
                    description1: "Learn more".to_string(),
                    description2: "About our company".to_string(),
                },
                SitelinkInput {
                    link_text: "Contact".to_string(),
                    final_url: "https://example.com/contact".to_string(),
                    description1: "Get in touch".to_string(),
                    description2: "Contact us today".to_string(),
                },
            ],
        );
        assert!(result.is_ok());
        let preview = result.ok().unwrap_or_default();
        assert_eq!(preview["operation"], "draft_sitelinks");
    }

    #[test]
    fn test_create_callouts_empty() {
        let config = Config::default();
        let result = create_callouts(&config, "123-456-7890", "555", vec![]);
        assert!(result.is_err());
    }

    #[test]
    fn test_create_callouts_too_long() {
        let config = Config::default();
        let result = create_callouts(&config, "123-456-7890", "555", vec!["A".repeat(26)]);
        assert!(result.is_err());
    }

    #[test]
    fn test_create_callouts_success() {
        let config = Config::default();
        let result = create_callouts(
            &config,
            "123-456-7890",
            "555",
            vec!["Free Shipping".to_string(), "24/7 Support".to_string()],
        );
        assert!(result.is_ok());
        let preview = result.ok().unwrap_or_default();
        assert_eq!(preview["operation"], "create_callouts");
    }

    /// A header this server doesn't recognise is NOT a hard error: the set is
    /// language-specific and Google is the authority. It goes through carrying
    /// a note so a typo is still visible in the preview.
    #[test]
    fn test_unknown_snippet_header_passes_through_with_note() {
        let config = Config::default();
        let result = create_structured_snippets(
            &config,
            "123-456-7890",
            "555",
            "InvalidHeader",
            vec!["value1".to_string()],
        );
        assert!(result.is_ok());
        let preview = result.ok().unwrap_or_default();
        let note = preview["changes"]["header_note"]
            .as_str()
            .unwrap_or_default();
        assert!(
            note.contains("InvalidHeader"),
            "note should name the header"
        );
        assert!(note.contains("language-specific"));
    }

    /// Regression: the pt-BR header the reference accounts actually use was
    /// rejected outright by the old English-only whitelist.
    #[test]
    fn test_localized_snippet_header_is_accepted_without_note() {
        let config = Config::default();
        let result = create_structured_snippets(
            &config,
            "123-456-7890",
            "555",
            "Serviços",
            vec!["Consulta".to_string(), "Histeroscopia".to_string()],
        );
        assert!(result.is_ok());
        let preview = result.ok().unwrap_or_default();
        assert_eq!(preview["changes"]["header"], "Serviços");
        assert!(
            preview["changes"]["header_note"].is_null(),
            "a known header must not be flagged"
        );
    }

    #[test]
    fn test_empty_snippet_header_is_rejected() {
        let config = Config::default();
        let result = create_structured_snippets(
            &config,
            "123-456-7890",
            "555",
            "   ",
            vec!["value1".to_string()],
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_create_structured_snippets_empty_values() {
        let config = Config::default();
        let result = create_structured_snippets(&config, "123-456-7890", "555", "Brands", vec![]);
        assert!(result.is_err());
    }

    #[test]
    fn test_create_structured_snippets_success() {
        let config = Config::default();
        let result = create_structured_snippets(
            &config,
            "123-456-7890",
            "555",
            "Brands",
            vec!["Nike".to_string(), "Adidas".to_string(), "Puma".to_string()],
        );
        assert!(result.is_ok());
        let preview = result.ok().unwrap_or_default();
        assert_eq!(preview["operation"], "create_structured_snippets");
    }

    #[test]
    fn test_draft_sitelinks_blocked() {
        let mut config = Config::default();
        config.safety.blocked_operations = vec!["draft_sitelinks".to_string()];
        let result = draft_sitelinks(
            &config,
            "123-456-7890",
            "555",
            vec![SitelinkInput {
                link_text: "Link".to_string(),
                final_url: "https://example.com".to_string(),
                description1: "Desc 1".to_string(),
                description2: "Desc 2".to_string(),
            }],
        );
        assert!(result.is_err());
        let err = result.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("blocked"));
    }

    #[test]
    fn test_create_callouts_blocked() {
        let mut config = Config::default();
        config.safety.blocked_operations = vec!["create_callouts".to_string()];
        let result = create_callouts(
            &config,
            "123-456-7890",
            "555",
            vec!["Free Shipping".to_string()],
        );
        assert!(result.is_err());
        let err = result.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("blocked"));
    }

    #[test]
    fn test_create_structured_snippets_blocked() {
        let mut config = Config::default();
        config.safety.blocked_operations = vec!["create_structured_snippets".to_string()];
        let result = create_structured_snippets(
            &config,
            "123-456-7890",
            "555",
            "Brands",
            vec!["Nike".to_string()],
        );
        assert!(result.is_err());
        let err = result.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("blocked"));
    }

    #[test]
    fn test_remove_extension_success() {
        let config = Config::default();
        let result = remove_extension(&config, "123-456-7890", "555", "999", "SITELINK");
        assert!(result.is_ok());
        let preview = result.ok().unwrap_or_default();
        assert_eq!(preview["operation"], "remove_extension");
        assert_eq!(preview["requires_double_confirm"], true);
        assert_eq!(preview["changes"]["campaign_id"], "555");
        assert_eq!(preview["changes"]["asset_id"], "999");
        assert_eq!(preview["changes"]["field_type"], "SITELINK");
    }

    #[test]
    fn test_remove_extension_blocked() {
        let mut config = Config::default();
        config.safety.blocked_operations = vec!["remove_extension".to_string()];
        let result = remove_extension(&config, "123-456-7890", "555", "999", "SITELINK");
        assert!(result.is_err());
        let err = result.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("blocked"));
    }

    #[test]
    fn test_remove_customer_extension_success() {
        let config = Config::default();
        let res = remove_customer_extension(&config, "123-456-7890", "423613700764", "sitelink");
        let preview = res.expect("ok");

        assert_eq!(preview["operation"], "remove_customer_extension");
        assert_eq!(preview["entity_type"], "customer_asset");
        assert_eq!(preview["requires_double_confirm"], true);
        assert_eq!(preview["changes"]["level"], "CUSTOMER");
        assert_eq!(preview["changes"]["asset_id"], "423613700764");
        assert_eq!(preview["changes"]["field_type"], "SITELINK");

        let plan_id = preview["plan_id"].as_str().expect("plan_id present");
        let plan = crate::safety::preview::get_plan(plan_id).expect("plan stored");
        assert_eq!(plan.mutate_operations.len(), 1);
        assert_eq!(
            plan.mutate_operations[0]["customerAssetOperation"]["remove"],
            "customers/1234567890/customerAssets/423613700764~SITELINK"
        );
    }

    #[test]
    fn test_remove_customer_extension_validation_and_blocked() {
        let config = Config::default();
        assert!(remove_customer_extension(&config, "1234567890", "", "SITELINK").is_err());
        assert!(remove_customer_extension(&config, "1234567890", "abc", "SITELINK").is_err());
        assert!(remove_customer_extension(&config, "1234567890", "999", "   ").is_err());

        let mut blocked = Config::default();
        blocked.safety.blocked_operations = vec!["remove_customer_extension".to_string()];
        let err = remove_customer_extension(&blocked, "1234567890", "999", "SITELINK")
            .expect_err("blocked operation must fail");
        assert!(err.to_string().contains("blocked"));
    }

    #[test]
    fn test_remove_ad_group_extension_success_and_validation() {
        let config = Config::default();
        let res = remove_ad_group_extension(
            &config,
            "123-456-7890",
            "199897746883",
            "423613700764",
            "sitelink",
        );
        let preview = res.expect("ok");

        assert_eq!(preview["operation"], "remove_ad_group_extension");
        assert_eq!(preview["entity_type"], "ad_group_asset");
        assert_eq!(preview["requires_double_confirm"], true);
        assert_eq!(preview["changes"]["level"], "AD_GROUP");
        assert_eq!(preview["changes"]["field_type"], "SITELINK");

        let plan_id = preview["plan_id"].as_str().expect("plan_id present");
        let plan = crate::safety::preview::get_plan(plan_id).expect("plan stored");
        assert_eq!(plan.mutate_operations.len(), 1);
        assert_eq!(
            plan.mutate_operations[0]["adGroupAssetOperation"]["remove"],
            "customers/1234567890/adGroupAssets/199897746883~423613700764~SITELINK"
        );
        crate::safety::preview::remove_plan(plan_id);

        assert!(remove_ad_group_extension(&config, "1234567890", "", "999", "SITELINK").is_err());
        assert!(
            remove_ad_group_extension(&config, "1234567890", "abc", "999", "SITELINK").is_err()
        );
        assert!(
            remove_ad_group_extension(&config, "1234567890", "111", "abc", "SITELINK").is_err()
        );
        assert!(remove_ad_group_extension(&config, "1234567890", "111", "999", "   ").is_err());

        let mut blocked = Config::default();
        blocked.safety.blocked_operations = vec!["remove_ad_group_extension".to_string()];
        let err = remove_ad_group_extension(&blocked, "1234567890", "111", "999", "SITELINK")
            .expect_err("blocked operation must fail");
        let msg = err.to_string();
        assert!(msg.contains("blocked"));
    }

    #[test]
    fn test_remove_ad_group_extensions_batch_success_and_validation() {
        let config = Config::default();
        let links = vec![
            AdGroupExtensionRemoveInput {
                ad_group_id: "199897746883".to_string(),
                asset_id: "423613700764".to_string(),
                field_type: "sitelink".to_string(),
            },
            AdGroupExtensionRemoveInput {
                ad_group_id: "199897746883".to_string(),
                asset_id: "423613700765".to_string(),
                field_type: "SITELINK".to_string(),
            },
        ];

        let preview = remove_ad_group_extensions(&config, "123-456-7890", &links)
            .expect("batch removal succeeds");
        assert_eq!(preview["operation"], "remove_ad_group_extensions");
        assert_eq!(preview["requires_double_confirm"], true);
        assert_eq!(preview["changes"]["count"], 2);

        let plan_id = preview["plan_id"].as_str().expect("plan_id");
        let plan = crate::safety::preview::get_plan(plan_id).expect("plan stored");
        assert_eq!(plan.mutate_operations.len(), 2);
        assert_eq!(
            plan.mutate_operations[1]["adGroupAssetOperation"]["remove"],
            "customers/1234567890/adGroupAssets/199897746883~423613700765~SITELINK"
        );
        crate::safety::preview::remove_plan(plan_id);

        // Duplicate rejected
        let dup = vec![links[0].clone(), links[0].clone()];
        let err = remove_ad_group_extensions(&config, "1234567890", &dup)
            .expect_err("duplicate must fail");
        let msg = err.to_string();
        assert!(msg.contains("Duplicate"));

        // Empty rejected
        assert!(remove_ad_group_extensions(&config, "1234567890", &[]).is_err());

        // Blocked
        let mut blocked = Config::default();
        blocked.safety.blocked_operations = vec!["remove_ad_group_extensions".to_string()];
        let err = remove_ad_group_extensions(&blocked, "1234567890", &links)
            .expect_err("blocked batch removal must fail");
        let msg = err.to_string();
        assert!(msg.contains("blocked"));
    }
}
