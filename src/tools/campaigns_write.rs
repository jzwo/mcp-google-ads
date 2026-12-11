use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::client::GoogleAdsClient;
use crate::config::Config;
use crate::error::Result;
use crate::models::{AdStatus, GeoTargetType, NextActionHint};
use crate::safety::guards::{check_blocked_operation, check_budget_cap, validate_final_url};
use crate::safety::preview::{store_plan, ChangePlan};

/// Convert a dollar amount to micros (Google Ads uses micros: $1 = 1_000_000).
fn dollars_to_micros(dollars: f64) -> i64 {
    (dollars * 1_000_000.0) as i64
}

/// Parameters for drafting a new campaign.
///
/// `status` defaults to [`AdStatus::Paused`] when `None` — newly drafted
/// campaigns ship paused for safety. The chosen status is echoed back in
/// the response as `status_after_apply`; when paused, a `next_action_hint`
/// also describes how to enable the campaign via the `enable_entity` MCP
/// tool (zero UI action required).
pub struct DraftCampaignParams<'a> {
    pub config: &'a Config,
    pub customer_id: &'a str,
    pub campaign_name: &'a str,
    pub daily_budget: f64,
    pub bidding_strategy: &'a str,
    pub target_cpa: Option<f64>,
    pub target_roas: Option<f64>,
    pub channel_type: &'a str,
    pub ad_group_name: &'a str,
    pub keywords: Vec<KeywordInput>,
    pub geo_target_ids: Vec<String>,
    pub language_ids: Vec<String>,
    /// Lifecycle status to create the campaign in. `None` -> default `PAUSED`.
    pub status: Option<AdStatus>,
}

/// Draft a new campaign with budget, ad group, and optional keywords.
///
/// All entities are created in PAUSED status. Uses temporary resource IDs
/// (negative IDs) to link entities: -1 for budget, -2 for campaign, -3 for ad group.
///
/// Returns a ChangePlan preview that must be confirmed via `confirm_and_apply`.
pub fn draft_campaign(params: &DraftCampaignParams) -> Result<serde_json::Value> {
    check_budget_cap(params.daily_budget, &params.config.safety)?;
    check_blocked_operation("draft_campaign", &params.config.safety)?;

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(params.customer_id);
    let mut operations: Vec<serde_json::Value> = Vec::new();

    // 1. Campaign budget (temp resource ID -1)
    let budget_resource = format!("customers/{}/campaignBudgets/-1", cid);
    operations.push(json!({
        "campaignBudgetOperation": {
            "create": {
                "name": format!("{} Budget", params.campaign_name),
                "amountMicros": dollars_to_micros(params.daily_budget).to_string(),
                "deliveryMethod": "STANDARD",
                // The API defaults explicitly_shared to TRUE, and campaign-level
                // Smart Bidding (e.g. maximizeConversions) is rejected on shared
                // budgets with BIDDING_STRATEGY_TYPE_INCOMPATIBLE_WITH_SHARED_BUDGET.
                // This budget is created for exactly one campaign, so make it
                // non-shared.
                "explicitlyShared": false,
                "resourceName": budget_resource
            }
        }
    }));

    // 2. Campaign (temp resource ID -2)
    let campaign_resource = format!("customers/{}/campaigns/-2", cid);
    let campaign_status = params.status.unwrap_or_default();
    let mut campaign_create = json!({
        "name": params.campaign_name,
        "status": campaign_status.as_api_str(),
        "advertisingChannelType": params.channel_type,
        "campaignBudget": budget_resource,
        "resourceName": campaign_resource,
        // Required by EU TTPA regulation (Oct 2025+). Defaults to false; users
        // running political ads must change this in the UI after creation.
        "containsEuPoliticalAdvertising": "DOES_NOT_CONTAIN_EU_POLITICAL_ADVERTISING"
    });

    if let Some(network_settings) = network_settings_for_channel(params.channel_type) {
        campaign_create
            .as_object_mut()
            .map(|o| o.insert("networkSettings".to_string(), network_settings));
    }

    // Apply bidding strategy
    apply_bidding_strategy(
        &mut campaign_create,
        params.bidding_strategy,
        params.target_cpa,
        params.target_roas,
    );

    operations.push(json!({
        "campaignOperation": {
            "create": campaign_create
        }
    }));

    // 3. Geo targets
    for geo_id in &params.geo_target_ids {
        operations.push(json!({
            "campaignCriterionOperation": {
                "create": {
                    "campaign": campaign_resource,
                    "location": {
                        "geoTargetConstant": format!("geoTargetConstants/{}", geo_id)
                    }
                }
            }
        }));
    }

    // 4. Language targets
    for lang_id in &params.language_ids {
        operations.push(json!({
            "campaignCriterionOperation": {
                "create": {
                    "campaign": campaign_resource,
                    "language": {
                        "languageConstant": format!("languageConstants/{}", lang_id)
                    }
                }
            }
        }));
    }

    // 5. Ad group (temp resource ID -3)
    let ad_group_resource = format!("customers/{}/adGroups/-3", cid);
    let ad_group_type = match params.channel_type {
        "SEARCH" => "SEARCH_STANDARD",
        "DISPLAY" => "DISPLAY_STANDARD",
        _ => "SEARCH_STANDARD",
    };
    // Ad group inherits the campaign-level status — keeping both PAUSED
    // (or both ENABLED) avoids a half-running campaign state.
    operations.push(json!({
        "adGroupOperation": {
            "create": {
                "name": params.ad_group_name,
                "campaign": campaign_resource,
                "status": campaign_status.as_api_str(),
                "type": ad_group_type,
                "resourceName": ad_group_resource
            }
        }
    }));

    // 6. Keywords (optional)
    for kw in &params.keywords {
        let mut criterion = json!({
            "adGroup": ad_group_resource,
            "keyword": {
                "text": kw.text,
                "matchType": kw.match_type
            }
        });
        if let Some(ref url) = kw.final_url {
            validate_final_url(url)?;
            if let Some(obj) = criterion.as_object_mut() {
                obj.insert("finalUrls".to_string(), json!([url]));
            }
        }
        operations.push(json!({
            "adGroupCriterionOperation": {
                "create": criterion
            }
        }));
    }

    let changes = json!({
        "campaign_name": params.campaign_name,
        "daily_budget": params.daily_budget,
        "bidding_strategy": params.bidding_strategy,
        "target_cpa": params.target_cpa,
        "target_roas": params.target_roas,
        "channel_type": params.channel_type,
        "ad_group_name": params.ad_group_name,
        "keywords_count": params.keywords.len(),
        "geo_targets": params.geo_target_ids,
        "languages": params.language_ids,
        "status": campaign_status.as_api_str()
    });

    let mut plan = ChangePlan::new(
        "draft_campaign".to_string(),
        "campaign".to_string(),
        "new".to_string(),
        cid.clone(),
        changes,
        false,
        operations,
    )
    .with_status_after_apply(campaign_status);

    if campaign_status == AdStatus::Paused {
        plan = plan.with_next_action_hint(NextActionHint::enable_parent_campaign_after_create(
            "customers/{cid}/campaigns/-2",
        ));
    }

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// Parameters for updating an existing campaign.
pub struct UpdateCampaignParams<'a> {
    pub config: &'a Config,
    pub customer_id: &'a str,
    pub campaign_id: &'a str,
    /// Optional new name for the campaign. Must not be empty or whitespace-only.
    pub name: Option<&'a str>,
    pub bidding_strategy: Option<&'a str>,
    /// Optional portfolio bidding strategy ID (bare numeric ID or
    /// `customers/{cid}/biddingStrategies/{id}`). Mutually exclusive with
    /// `bidding_strategy`, `target_cpa`, and `target_roas`.
    pub portfolio_bidding_strategy_id: Option<&'a str>,
    pub target_cpa: Option<f64>,
    pub target_roas: Option<f64>,
    pub daily_budget: Option<f64>,
    /// Full resource name of the campaign's budget
    /// (`customers/{cid}/campaignBudgets/{budgetId}`). Required when
    /// `daily_budget` is set — campaign budgets have their own IDs, distinct
    /// from the campaign ID, so the caller must resolve it first via
    /// [`resolve_campaign_budget_resource`].
    pub budget_resource_name: Option<&'a str>,
    pub geo_target_ids: Vec<String>,
    pub language_ids: Vec<String>,
    /// Optional toggle for AI Max for Search campaigns
    /// (`campaign.ai_max_setting.enable_ai_max`).
    pub enable_ai_max: Option<bool>,
    /// Optional campaign-level asset automation settings
    /// (`campaign.asset_automation_settings`), e.g. opting out of
    /// `TEXT_ASSET_AUTOMATION` or `FINAL_URL_EXPANSION_TEXT_ASSET_AUTOMATION`.
    pub asset_automation_settings: Vec<AssetAutomationSettingInput>,
}

/// Update an existing campaign's settings.
///
/// Only changed fields are included in the update operation. All campaign-level
/// field updates (name, bidding, AI Max, asset automation settings) are merged
/// into a single `campaignOperation.update` with an exact `updateMask`.
/// Returns a ChangePlan preview that must be confirmed via `confirm_and_apply`.
pub fn update_campaign(params: &UpdateCampaignParams) -> Result<serde_json::Value> {
    check_blocked_operation("update_campaign", &params.config.safety)?;

    if params.bidding_strategy.is_some() && params.portfolio_bidding_strategy_id.is_some() {
        return Err(crate::error::McpGoogleAdsError::Validation(
            "Cannot set both bidding_strategy and portfolio_bidding_strategy_id in the same \
             update — a campaign uses either a standard strategy or a portfolio bidding strategy"
                .to_string(),
        ));
    }

    if params.portfolio_bidding_strategy_id.is_some()
        && (params.target_cpa.is_some() || params.target_roas.is_some())
    {
        return Err(crate::error::McpGoogleAdsError::Validation(
            "target_cpa and target_roas cannot be set alongside portfolio_bidding_strategy_id \
             — configure targets on the portfolio bidding strategy itself"
                .to_string(),
        ));
    }

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(params.customer_id);
    let campaign_resource = format!("customers/{}/campaigns/{}", cid, params.campaign_id);
    let mut operations: Vec<serde_json::Value> = Vec::new();
    let mut changes = serde_json::Map::new();

    // Budget update
    if let Some(budget) = params.daily_budget {
        check_budget_cap(budget, &params.config.safety)?;

        // A campaign budget has its own resource ID, distinct from the campaign
        // ID. The caller must resolve it (via `resolve_campaign_budget_resource`)
        // and pass it in — reusing the campaign ID here would target a
        // non-existent budget and fail with RESOURCE_NOT_FOUND.
        let budget_resource = params.budget_resource_name.ok_or_else(|| {
            crate::error::McpGoogleAdsError::Validation(
                "daily_budget update requires the campaign's budget resource name; \
                 resolve it first via resolve_campaign_budget_resource"
                    .to_string(),
            )
        })?;

        changes.insert("daily_budget".to_string(), json!(budget));
        // Note: campaign budgets can be shared across campaigns; updating the
        // amount affects every campaign that uses this budget.
        operations.push(json!({
            "campaignBudgetOperation": {
                "update": {
                    "resourceName": budget_resource,
                    "amountMicros": dollars_to_micros(budget).to_string()
                },
                "updateMask": "amountMicros"
            }
        }));
    }

    // Campaign resource updates (name, bidding, AI Max, asset automation)
    let mut campaign_update = json!({
        "resourceName": campaign_resource
    });
    let mut update_mask_fields: Vec<String> = Vec::new();

    if let Some(name) = params.name {
        if name.trim().is_empty() {
            return Err(crate::error::McpGoogleAdsError::Validation(
                "Campaign name must not be empty".to_string(),
            ));
        }
        campaign_update["name"] = json!(name);
        update_mask_fields.push("name".to_string());
        changes.insert("name".to_string(), json!(name));
    }

    if let Some(strategy) = params.bidding_strategy {
        changes.insert("bidding_strategy".to_string(), json!(strategy));

        apply_bidding_strategy_update(
            &mut campaign_update,
            &mut update_mask_fields,
            strategy,
            params.target_cpa,
            params.target_roas,
        );

        if let Some(cpa) = params.target_cpa {
            changes.insert("target_cpa".to_string(), json!(cpa));
        }
        if let Some(roas) = params.target_roas {
            changes.insert("target_roas".to_string(), json!(roas));
        }
    }

    if let Some(strategy_id) = params.portfolio_bidding_strategy_id {
        let strategy_resource = normalize_portfolio_bidding_strategy_resource(&cid, strategy_id)?;
        campaign_update["biddingStrategy"] = json!(strategy_resource);
        update_mask_fields.push("biddingStrategy".to_string());
        changes.insert(
            "portfolio_bidding_strategy".to_string(),
            json!(strategy_resource),
        );
    }

    if let Some(enabled) = params.enable_ai_max {
        campaign_update["aiMaxSetting"] = json!({
            "enableAiMax": enabled
        });
        update_mask_fields.push("aiMaxSetting.enableAiMax".to_string());
        changes.insert("enable_ai_max".to_string(), json!(enabled));
    }

    if !params.asset_automation_settings.is_empty() {
        let mut settings_json = Vec::with_capacity(params.asset_automation_settings.len());
        let mut summary = Vec::with_capacity(params.asset_automation_settings.len());
        for entry in &params.asset_automation_settings {
            let automation_type = normalize_asset_automation_type(&entry.asset_automation_type)?;
            let automation_status =
                normalize_asset_automation_status(&entry.asset_automation_status)?;
            settings_json.push(json!({
                "assetAutomationType": automation_type,
                "assetAutomationStatus": automation_status
            }));
            summary.push(json!({
                "asset_automation_type": automation_type,
                "asset_automation_status": automation_status
            }));
        }
        campaign_update["assetAutomationSettings"] = json!(settings_json);
        update_mask_fields.push("assetAutomationSettings".to_string());
        changes.insert("asset_automation_settings".to_string(), json!(summary));
    }

    if !update_mask_fields.is_empty() {
        operations.push(json!({
            "campaignOperation": {
                "update": campaign_update,
                "updateMask": update_mask_fields.join(",")
            }
        }));
    }

    // Geo target additions
    if !params.geo_target_ids.is_empty() {
        changes.insert(
            "geo_targets_added".to_string(),
            json!(params.geo_target_ids),
        );
        for geo_id in &params.geo_target_ids {
            operations.push(json!({
                "campaignCriterionOperation": {
                    "create": {
                        "campaign": campaign_resource,
                        "location": {
                            "geoTargetConstant": format!("geoTargetConstants/{}", geo_id)
                        }
                    }
                }
            }));
        }
    }

    // Language target additions
    if !params.language_ids.is_empty() {
        changes.insert("languages_added".to_string(), json!(params.language_ids));
        for lang_id in &params.language_ids {
            operations.push(json!({
                "campaignCriterionOperation": {
                    "create": {
                        "campaign": campaign_resource,
                        "language": {
                            "languageConstant": format!("languageConstants/{}", lang_id)
                        }
                    }
                }
            }));
        }
    }

    if operations.is_empty() {
        return Err(crate::error::McpGoogleAdsError::Validation(
            "No changes specified for campaign update".to_string(),
        ));
    }

    let plan = ChangePlan::new(
        "update_campaign".to_string(),
        "campaign".to_string(),
        params.campaign_id.to_string(),
        cid,
        serde_json::Value::Object(changes),
        false,
        operations,
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// Resolve a campaign's budget resource name by querying its `campaign_budget`.
///
/// Campaign budgets have their own resource IDs, distinct from the campaign ID,
/// so a daily-budget update must target the real budget resource. Runs
/// `SELECT campaign.campaign_budget FROM campaign WHERE campaign.id = {id}`
/// and returns the `customers/{cid}/campaignBudgets/{budgetId}` resource name.
pub async fn resolve_campaign_budget_resource(
    client: &GoogleAdsClient,
    customer_id: &str,
    campaign_id: &str,
) -> Result<String> {
    let query = format!(
        "SELECT campaign.campaign_budget FROM campaign WHERE campaign.id = {}",
        campaign_id
    );
    let rows = client.search(customer_id, &query).await?;

    rows.first()
        .and_then(|row| row.get("campaign"))
        .and_then(|c| c.get("campaignBudget"))
        .and_then(|b| b.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| {
            crate::error::McpGoogleAdsError::Validation(format!(
                "Could not resolve a campaign budget for campaign {} — \
                 the campaign may not exist or has no associated budget",
                campaign_id
            ))
        })
}

/// Set a campaign's geo target type setting (`campaign.geo_target_type_setting`).
///
/// Sets `positive_geo_target_type` and/or `negative_geo_target_type` via a
/// `campaignOperation.update` with a matching field mask. At least one of the
/// two must be provided; otherwise the call fails with a validation error
/// (mirroring `update_campaign`'s "no changes" guard).
///
/// The common use is switching a campaign to `PRESENCE` so ads serve only to
/// people physically in (or regularly in) the targeted locations, instead of
/// the API default `PRESENCE_OR_INTEREST` which also serves people who merely
/// show interest in them.
///
/// Returns a [`ChangePlan`] preview to confirm via `confirm_and_apply`.
pub fn set_campaign_geo_target_type(
    config: &Config,
    customer_id: &str,
    campaign_id: &str,
    positive_geo_target_type: Option<GeoTargetType>,
    negative_geo_target_type: Option<GeoTargetType>,
) -> Result<serde_json::Value> {
    check_blocked_operation("set_campaign_geo_target_type", &config.safety)?;

    if positive_geo_target_type.is_none() && negative_geo_target_type.is_none() {
        return Err(crate::error::McpGoogleAdsError::Validation(
            "No geo target type specified; set positive_geo_target_type and/or \
             negative_geo_target_type"
                .to_string(),
        ));
    }

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(customer_id);
    let campaign_resource = format!("customers/{}/campaigns/{}", cid, campaign_id);

    let mut setting = serde_json::Map::new();
    let mut update_mask_fields: Vec<String> = Vec::new();
    let mut changes = serde_json::Map::new();

    if let Some(pos) = positive_geo_target_type {
        setting.insert("positiveGeoTargetType".to_string(), json!(pos.as_api_str()));
        update_mask_fields.push("geoTargetTypeSetting.positiveGeoTargetType".to_string());
        changes.insert(
            "positive_geo_target_type".to_string(),
            json!(pos.as_api_str()),
        );
    }
    if let Some(neg) = negative_geo_target_type {
        setting.insert("negativeGeoTargetType".to_string(), json!(neg.as_api_str()));
        update_mask_fields.push("geoTargetTypeSetting.negativeGeoTargetType".to_string());
        changes.insert(
            "negative_geo_target_type".to_string(),
            json!(neg.as_api_str()),
        );
    }

    let operations = vec![json!({
        "campaignOperation": {
            "update": {
                "resourceName": campaign_resource,
                "geoTargetTypeSetting": serde_json::Value::Object(setting)
            },
            "updateMask": update_mask_fields.join(",")
        }
    })];

    let plan = ChangePlan::new(
        "set_campaign_geo_target_type".to_string(),
        "campaign".to_string(),
        campaign_id.to_string(),
        cid,
        serde_json::Value::Object(changes),
        false,
        operations,
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// Parameters for updating a shared (or standalone) campaign budget directly.
pub struct UpdateSharedBudgetParams<'a> {
    pub config: &'a Config,
    pub customer_id: &'a str,
    /// Numeric budget ID or full `customers/{cid}/campaignBudgets/{id}` resource name.
    pub budget_id: &'a str,
    /// Optional new daily budget amount in account currency units (> 0, capped by `max_daily_budget`).
    pub daily_budget: Option<f64>,
    /// Optional new budget name (must not be empty).
    pub name: Option<&'a str>,
}

fn normalize_campaign_budget_resource(cid: &str, raw: &str) -> Result<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(crate::error::McpGoogleAdsError::Validation(
            "budget_id must not be empty".to_string(),
        ));
    }

    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        return Ok((
            trimmed.to_string(),
            format!("customers/{}/campaignBudgets/{}", cid, trimmed),
        ));
    }

    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.len() == 4
        && parts[0] == "customers"
        && parts[2] == "campaignBudgets"
        && !parts[1].is_empty()
        && parts[1].chars().all(|c| c.is_ascii_digit())
        && !parts[3].is_empty()
        && parts[3].chars().all(|c| c.is_ascii_digit())
    {
        if parts[1] != cid {
            return Err(crate::error::McpGoogleAdsError::Validation(format!(
                "budget_id '{}' belongs to customer '{}', not '{}'",
                trimmed, parts[1], cid
            )));
        }
        return Ok((parts[3].to_string(), trimmed.to_string()));
    }

    Err(crate::error::McpGoogleAdsError::Validation(format!(
        "Invalid budget_id '{}': pass a numeric budget ID or 'customers/{}/campaignBudgets/<id>'",
        trimmed, cid
    )))
}

/// Update a shared (or standalone) campaign budget's daily amount and/or name.
///
/// Emits `campaignBudgetOperation.update` with an exact camelCase `updateMask`.
/// Enforces `config.safety.max_daily_budget` when `daily_budget` is provided.
/// Returns a ChangePlan preview that must be confirmed via `confirm_and_apply`.
pub fn update_shared_budget(params: &UpdateSharedBudgetParams) -> Result<serde_json::Value> {
    check_blocked_operation("update_shared_budget", &params.config.safety)?;

    let cid = crate::client::GoogleAdsClient::normalize_customer_id(params.customer_id);
    let (budget_id_clean, budget_resource) =
        normalize_campaign_budget_resource(&cid, params.budget_id)?;

    let mut budget_update = json!({
        "resourceName": budget_resource
    });
    let mut update_mask_fields: Vec<String> = Vec::new();
    let mut changes = serde_json::Map::new();
    changes.insert("budget_id".to_string(), json!(budget_id_clean));
    changes.insert("resource_name".to_string(), json!(budget_resource));

    if let Some(budget) = params.daily_budget {
        if !budget.is_finite() || budget <= 0.0 {
            return Err(crate::error::McpGoogleAdsError::Validation(format!(
                "daily_budget must be a positive finite number, got {}",
                budget
            )));
        }
        check_budget_cap(budget, &params.config.safety)?;
        let micros = dollars_to_micros(budget);
        budget_update["amountMicros"] = json!(micros.to_string());
        update_mask_fields.push("amountMicros".to_string());
        changes.insert("daily_budget".to_string(), json!(budget));
        changes.insert("amount_micros".to_string(), json!(micros));
    }

    if let Some(raw_name) = params.name {
        let trimmed = raw_name.trim();
        if trimmed.is_empty() {
            return Err(crate::error::McpGoogleAdsError::Validation(
                "Shared budget name must not be empty".to_string(),
            ));
        }
        budget_update["name"] = json!(trimmed);
        update_mask_fields.push("name".to_string());
        changes.insert("name".to_string(), json!(trimmed));
    }

    if update_mask_fields.is_empty() {
        return Err(crate::error::McpGoogleAdsError::Validation(
            "No changes specified for update_shared_budget; provide daily_budget and/or name"
                .to_string(),
        ));
    }

    changes.insert(
        "note".to_string(),
        json!("Updating a shared campaign budget affects every campaign attached to it"),
    );

    let operation = json!({
        "campaignBudgetOperation": {
            "update": budget_update,
            "updateMask": update_mask_fields.join(",")
        }
    });

    let plan = ChangePlan::new(
        "update_shared_budget".to_string(),
        "campaign_budget".to_string(),
        budget_id_clean,
        cid,
        serde_json::Value::Object(changes),
        false,
        vec![operation],
    );

    let preview = plan.to_preview();
    store_plan(plan);
    Ok(preview)
}

/// One entry for a campaign's `asset_automation_settings` list.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AssetAutomationSettingInput {
    /// Google Ads API `AssetAutomationType` enum value, e.g.
    /// `TEXT_ASSET_AUTOMATION`, `FINAL_URL_EXPANSION_TEXT_ASSET_AUTOMATION`,
    /// `GENERATE_IMAGE_EXTRACTION`, `GENERATE_ENHANCED_YOUTUBE_VIDEOS`, or
    /// `AUTOMATED_VIDEO_CRAWL`.
    pub asset_automation_type: String,
    /// Google Ads API `AssetAutomationStatus` enum value: `OPTED_IN` or `OPTED_OUT`.
    pub asset_automation_status: String,
}

/// Normalize a portfolio bidding strategy ID into its full resource name.
///
/// Accepts either a bare numeric ID (`"123456"`) or an explicit resource name
/// (`"customers/{cid}/biddingStrategies/123456"`).
fn normalize_portfolio_bidding_strategy_resource(cid: &str, strategy_id: &str) -> Result<String> {
    let trimmed = strategy_id.trim();
    if trimmed.is_empty() {
        return Err(crate::error::McpGoogleAdsError::Validation(
            "portfolio_bidding_strategy_id must not be empty".to_string(),
        ));
    }

    if let Some(rest) = trimmed.strip_prefix("customers/") {
        let mut parts = rest.split('/');
        let cust = parts.next().unwrap_or_default();
        let kind = parts.next().unwrap_or_default();
        let id = parts.next().unwrap_or_default();
        if parts.next().is_none()
            && !cust.is_empty()
            && cust.chars().all(|c| c.is_ascii_digit())
            && kind == "biddingStrategies"
            && !id.is_empty()
            && id.chars().all(|c| c.is_ascii_digit())
        {
            return Ok(trimmed.to_string());
        }
        return Err(crate::error::McpGoogleAdsError::Validation(format!(
            "Invalid portfolio_bidding_strategy_id '{}'. Expected a numeric ID or \
             'customers/{{cid}}/biddingStrategies/{{id}}'",
            strategy_id
        )));
    }

    if !trimmed.chars().all(|c| c.is_ascii_digit()) {
        return Err(crate::error::McpGoogleAdsError::Validation(format!(
            "Invalid portfolio_bidding_strategy_id '{}'. Expected a numeric ID or \
             'customers/{{cid}}/biddingStrategies/{{id}}'",
            strategy_id
        )));
    }

    Ok(format!("customers/{}/biddingStrategies/{}", cid, trimmed))
}

/// Validate and uppercase an `AssetAutomationType` enum string.
///
/// Google adds new automation types across API revisions, so the server checks
/// syntactic validity (`SCREAMING_SNAKE_CASE` identifier) and lets the API
/// validate campaign-type compatibility.
fn normalize_asset_automation_type(raw: &str) -> Result<String> {
    let normalized = raw.trim().to_uppercase();
    let starts_ascii_upper = normalized
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_uppercase());
    let valid_chars = normalized
        .chars()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if !starts_ascii_upper || !valid_chars {
        return Err(crate::error::McpGoogleAdsError::Validation(format!(
            "Invalid asset_automation_type '{}'. Expected a SCREAMING_SNAKE_CASE \
             AssetAutomationType enum value (e.g. TEXT_ASSET_AUTOMATION, \
             FINAL_URL_EXPANSION_TEXT_ASSET_AUTOMATION)",
            raw
        )));
    }
    Ok(normalized)
}

/// Validate and uppercase an `AssetAutomationStatus` enum string.
fn normalize_asset_automation_status(raw: &str) -> Result<String> {
    let normalized = raw.trim().to_uppercase();
    match normalized.as_str() {
        "OPTED_IN" | "OPTED_OUT" => Ok(normalized),
        _ => Err(crate::error::McpGoogleAdsError::Validation(format!(
            "Invalid asset_automation_status '{}'. Must be OPTED_IN or OPTED_OUT",
            raw
        ))),
    }
}

/// Input for a keyword to add during campaign drafting.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct KeywordInput {
    pub text: String,
    pub match_type: String,
    /// Optional keyword-level final URL override. When set, clicks on this
    /// keyword route to this landing page (`ad_group_criterion.final_urls`)
    /// instead of inheriting the ad's final URL. Must be an absolute http(s)
    /// URL. Omit to inherit the ad's final URL.
    pub final_url: Option<String>,
}

/// Build the `networkSettings` payload appropriate for an advertising channel.
///
/// The settings must match the channel: a DISPLAY campaign with
/// `targetGoogleSearch: true` is rejected with
/// OPERATION_NOT_PERMITTED_FOR_CONTEXT on `network_settings.target_google_search`.
///
/// - SEARCH: Google Search only. Search partners and Display expansion are
///   deliberately off — both default to opt-in spend that most advertisers
///   don't want; they can be enabled later via the UI or an update.
/// - DISPLAY: Display Network only.
/// - Anything else (VIDEO, PERFORMANCE_MAX, SHOPPING, …): `None` — omit the
///   field and let the API infer the valid networks for the channel.
fn network_settings_for_channel(channel_type: &str) -> Option<serde_json::Value> {
    match channel_type {
        "SEARCH" => Some(json!({
            "targetGoogleSearch": true,
            "targetSearchNetwork": false,
            "targetContentNetwork": false,
            "targetPartnerSearchNetwork": false
        })),
        "DISPLAY" => Some(json!({
            "targetGoogleSearch": false,
            "targetSearchNetwork": false,
            "targetContentNetwork": true,
            "targetPartnerSearchNetwork": false
        })),
        _ => None,
    }
}

/// Apply a bidding strategy to a campaign create JSON value.
///
/// Note: in Google Ads API v25, `bidding_strategy_type` on Campaign is
/// OUTPUT_ONLY. To use a standard bidding strategy at create time, set the
/// corresponding bidding sub-field (e.g. `manualCpc`, `targetSpend`,
/// `maximizeConversions`). The enum is then computed by the server.
fn apply_bidding_strategy(
    campaign: &mut serde_json::Value,
    strategy: &str,
    target_cpa: Option<f64>,
    target_roas: Option<f64>,
) {
    let obj = match campaign.as_object_mut() {
        Some(o) => o,
        None => return,
    };

    match strategy {
        "MAXIMIZE_CONVERSIONS" => {
            let mut mc = json!({});
            if let Some(cpa) = target_cpa {
                mc.as_object_mut().map(|m| {
                    m.insert(
                        "targetCpaMicros".to_string(),
                        json!(dollars_to_micros(cpa).to_string()),
                    )
                });
            }
            obj.insert("maximizeConversions".to_string(), mc);
        }
        "MAXIMIZE_CONVERSION_VALUE" => {
            let mut mcv = json!({});
            if let Some(roas) = target_roas {
                mcv.as_object_mut()
                    .map(|m| m.insert("targetRoas".to_string(), json!(roas)));
            }
            obj.insert("maximizeConversionValue".to_string(), mcv);
        }
        "TARGET_CPA" => {
            if let Some(cpa) = target_cpa {
                obj.insert(
                    "targetCpa".to_string(),
                    json!({ "targetCpaMicros": dollars_to_micros(cpa).to_string() }),
                );
            }
        }
        "TARGET_ROAS" => {
            if let Some(roas) = target_roas {
                obj.insert("targetRoas".to_string(), json!({ "targetRoas": roas }));
            }
        }
        "MANUAL_CPC" => {
            obj.insert("manualCpc".to_string(), json!({}));
        }
        "TARGET_SPEND" | "MAXIMIZE_CLICKS" => {
            // Maximize Clicks: empty targetSpend struct (cpcBidCeilingMicros optional).
            obj.insert("targetSpend".to_string(), json!({}));
        }
        "TARGET_IMPRESSION_SHARE" => {
            obj.insert("targetImpressionShare".to_string(), json!({}));
        }
        "PERCENT_CPC" => {
            obj.insert("percentCpc".to_string(), json!({}));
        }
        _ => {
            // Unknown strategy — surface the error early instead of sending an
            // OUTPUT_ONLY field that the API rejects with a generic 400.
            // We leave the bidding fields unset; the create call will fail
            // server-side with a clear message.
        }
    }
}

/// Apply bidding strategy fields for an update operation, tracking which fields go into updateMask.
///
/// The mask must name *leaf* fields. Every bidding scheme (`manualCpc`,
/// `maximizeConversions`, ...) is a message with subfields, and masking the
/// message itself is rejected with `FIELD_HAS_SUBFIELDS`. So each arm masks one
/// scalar subfield of its scheme — that is enough for the server to switch the
/// campaign onto that scheme, and it clears the subfield when no value is given
/// (e.g. MAXIMIZE_CONVERSIONS with no `target_cpa` means "no target CPA").
fn apply_bidding_strategy_update(
    campaign: &mut serde_json::Value,
    update_mask_fields: &mut Vec<String>,
    strategy: &str,
    target_cpa: Option<f64>,
    target_roas: Option<f64>,
) {
    let obj = match campaign.as_object_mut() {
        Some(o) => o,
        None => return,
    };

    match strategy {
        "MAXIMIZE_CONVERSIONS" => {
            // Send the target explicitly so the masked leaf always exists.
            // 0 means "no target CPA" — how the API expresses plain Maximize
            // Conversions.
            let cpa_micros = target_cpa.map(dollars_to_micros).unwrap_or(0);
            obj.insert(
                "maximizeConversions".to_string(),
                json!({ "targetCpaMicros": cpa_micros.to_string() }),
            );
            update_mask_fields.push("maximizeConversions.targetCpaMicros".to_string());
        }
        "MAXIMIZE_CONVERSION_VALUE" => {
            // 0 means "no target ROAS".
            let roas = target_roas.unwrap_or(0.0);
            obj.insert(
                "maximizeConversionValue".to_string(),
                json!({ "targetRoas": roas }),
            );
            update_mask_fields.push("maximizeConversionValue.targetRoas".to_string());
        }
        "TARGET_CPA" => {
            if let Some(cpa) = target_cpa {
                obj.insert(
                    "targetCpa".to_string(),
                    json!({ "targetCpaMicros": dollars_to_micros(cpa).to_string() }),
                );
                update_mask_fields.push("targetCpa.targetCpaMicros".to_string());
            }
        }
        "TARGET_ROAS" => {
            if let Some(roas) = target_roas {
                obj.insert("targetRoas".to_string(), json!({ "targetRoas": roas }));
                update_mask_fields.push("targetRoas.targetRoas".to_string());
            }
        }
        "MANUAL_CPC" => {
            // Enhanced CPC is sunset; false is the neutral value, and masking it
            // is what puts the campaign on Manual CPC.
            obj.insert(
                "manualCpc".to_string(),
                json!({ "enhancedCpcEnabled": false }),
            );
            update_mask_fields.push("manualCpc.enhancedCpcEnabled".to_string());
        }
        "TARGET_SPEND" | "MAXIMIZE_CLICKS" => {
            obj.insert("targetSpend".to_string(), json!({}));
            update_mask_fields.push("targetSpend.cpcBidCeilingMicros".to_string());
        }
        _ => {
            obj.insert("biddingStrategyType".to_string(), json!(strategy));
            update_mask_fields.push("biddingStrategyType".to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn test_dollars_to_micros() {
        assert_eq!(dollars_to_micros(1.0), 1_000_000);
        assert_eq!(dollars_to_micros(50.0), 50_000_000);
        assert_eq!(dollars_to_micros(0.5), 500_000);
    }

    #[test]
    fn test_draft_campaign_budget_cap_exceeded() {
        let mut config = Config::default();
        config.safety.max_daily_budget = 10.0;

        let result = draft_campaign(&DraftCampaignParams {
            config: &config,
            customer_id: "123-456-7890",
            campaign_name: "Test Campaign",
            daily_budget: 20.0, // exceeds cap
            bidding_strategy: "MAXIMIZE_CONVERSIONS",
            target_cpa: None,
            target_roas: None,
            channel_type: "SEARCH",
            ad_group_name: "Test Ad Group",
            keywords: vec![],
            geo_target_ids: vec![],
            language_ids: vec![],
            status: None,
        });

        assert!(result.is_err());
        let err = result.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("exceeds maximum"));
    }

    #[test]
    fn test_draft_campaign_blocked() {
        let mut config = Config::default();
        config.safety.blocked_operations = vec!["draft_campaign".to_string()];

        let result = draft_campaign(&DraftCampaignParams {
            config: &config,
            customer_id: "123-456-7890",
            campaign_name: "Test Campaign",
            daily_budget: 5.0,
            bidding_strategy: "MAXIMIZE_CONVERSIONS",
            target_cpa: None,
            target_roas: None,
            channel_type: "SEARCH",
            ad_group_name: "Test Ad Group",
            keywords: vec![],
            geo_target_ids: vec![],
            language_ids: vec![],
            status: None,
        });

        assert!(result.is_err());
        let err = result.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("blocked"));
    }

    #[test]
    fn test_draft_campaign_success() {
        let config = Config::default();

        let result = draft_campaign(&DraftCampaignParams {
            config: &config,
            customer_id: "123-456-7890",
            campaign_name: "Test Campaign",
            daily_budget: 5.0,
            bidding_strategy: "MAXIMIZE_CONVERSIONS",
            target_cpa: Some(10.0),
            target_roas: None,
            channel_type: "SEARCH",
            ad_group_name: "Test Ad Group",
            keywords: vec![KeywordInput {
                text: "test keyword".to_string(),
                match_type: "EXACT".to_string(),
                final_url: None,
            }],
            geo_target_ids: vec!["2840".to_string()],
            language_ids: vec!["1000".to_string()],
            status: None,
        });

        assert!(result.is_ok());
        let preview = result.ok().unwrap_or_default();
        assert_eq!(preview["operation"], "draft_campaign");
        assert_eq!(preview["status"], "PENDING_CONFIRMATION");
        assert!(preview["plan_id"].as_str().is_some());
    }

    #[test]
    fn test_update_campaign_no_changes() {
        let config = Config::default();

        let result = update_campaign(&UpdateCampaignParams {
            config: &config,
            customer_id: "123-456-7890",
            campaign_id: "12345",
            name: None,
            bidding_strategy: None,
            portfolio_bidding_strategy_id: None,
            target_cpa: None,
            target_roas: None,
            daily_budget: None,
            budget_resource_name: None,
            geo_target_ids: vec![],
            language_ids: vec![],
            enable_ai_max: None,
            asset_automation_settings: vec![],
        });

        assert!(result.is_err());
        let err = result.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("No changes"));
    }

    #[test]
    fn test_update_campaign_with_budget() {
        let config = Config::default();

        let result = update_campaign(&UpdateCampaignParams {
            config: &config,
            customer_id: "123-456-7890",
            campaign_id: "12345",
            name: None,
            bidding_strategy: None,
            portfolio_bidding_strategy_id: None,
            target_cpa: None,
            target_roas: None,
            daily_budget: Some(25.0),
            budget_resource_name: Some("customers/1234567890/campaignBudgets/987654321"),
            geo_target_ids: vec![],
            language_ids: vec![],
            enable_ai_max: None,
            asset_automation_settings: vec![],
        });

        assert!(result.is_ok());
        let preview = result.ok().unwrap_or_default();
        assert_eq!(preview["operation"], "update_campaign");

        // The budget operation must target the resolved budget resource — NOT a
        // resource built from the campaign ID (issue #5 regression guard).
        let plan_id = preview["plan_id"].as_str().unwrap_or_default();
        let plan = crate::safety::preview::get_plan(plan_id).expect("plan stored");
        let budget_op = plan
            .mutate_operations
            .iter()
            .find(|op| op.get("campaignBudgetOperation").is_some())
            .expect("budget operation present");
        let resource_name = budget_op["campaignBudgetOperation"]["update"]["resourceName"]
            .as_str()
            .unwrap_or_default();
        assert_eq!(
            resource_name,
            "customers/1234567890/campaignBudgets/987654321"
        );
        assert_ne!(resource_name, "customers/1234567890/campaignBudgets/12345");
    }

    #[test]
    fn test_update_campaign_budget_requires_resolved_resource_name() {
        // Setting daily_budget without resolving the budget resource name must
        // fail loudly instead of silently building a wrong resource (issue #5).
        let config = Config::default();

        let result = update_campaign(&UpdateCampaignParams {
            config: &config,
            customer_id: "123-456-7890",
            campaign_id: "12345",
            name: None,
            bidding_strategy: None,
            portfolio_bidding_strategy_id: None,
            target_cpa: None,
            target_roas: None,
            daily_budget: Some(25.0),
            budget_resource_name: None,
            geo_target_ids: vec![],
            language_ids: vec![],
            enable_ai_max: None,
            asset_automation_settings: vec![],
        });

        assert!(result.is_err());
        let err = result.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("budget resource name"));
    }

    #[test]
    fn test_update_campaign_budget_cap_exceeded() {
        let mut config = Config::default();
        config.safety.max_daily_budget = 10.0;

        let result = update_campaign(&UpdateCampaignParams {
            config: &config,
            customer_id: "123-456-7890",
            campaign_id: "12345",
            name: None,
            bidding_strategy: None,
            portfolio_bidding_strategy_id: None,
            target_cpa: None,
            target_roas: None,
            daily_budget: Some(20.0), // exceeds cap of 10.0
            budget_resource_name: Some("customers/1234567890/campaignBudgets/987654321"),
            geo_target_ids: vec![],
            language_ids: vec![],
            enable_ai_max: None,
            asset_automation_settings: vec![],
        });

        assert!(result.is_err());
        let err = result.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains("exceeds maximum"));
    }

    #[test]
    fn test_draft_campaign_default_status_paused_with_hint() {
        let config = Config::default();
        let preview = draft_campaign(&DraftCampaignParams {
            config: &config,
            customer_id: "123-456-7890",
            campaign_name: "C1",
            daily_budget: 5.0,
            bidding_strategy: "MAXIMIZE_CONVERSIONS",
            target_cpa: None,
            target_roas: None,
            channel_type: "SEARCH",
            ad_group_name: "AG1",
            keywords: vec![],
            geo_target_ids: vec![],
            language_ids: vec![],
            status: None,
        })
        .unwrap();
        assert_eq!(preview["status_after_apply"], "PAUSED");
        assert_eq!(preview["next_action_hint"]["tool"], "enable_entity");
    }

    #[test]
    fn test_draft_campaign_explicit_enabled_no_hint() {
        let config = Config::default();
        let preview = draft_campaign(&DraftCampaignParams {
            config: &config,
            customer_id: "123-456-7890",
            campaign_name: "C1",
            daily_budget: 5.0,
            bidding_strategy: "MAXIMIZE_CONVERSIONS",
            target_cpa: None,
            target_roas: None,
            channel_type: "SEARCH",
            ad_group_name: "AG1",
            keywords: vec![],
            geo_target_ids: vec![],
            language_ids: vec![],
            status: Some(AdStatus::Enabled),
        })
        .unwrap();
        assert_eq!(preview["status_after_apply"], "ENABLED");
        assert!(preview.get("next_action_hint").is_none() || preview["next_action_hint"].is_null());
    }

    /// Draft a campaign with the given channel type and return the stored
    /// plan's mutate operations for payload inspection.
    fn draft_ops_for_channel(channel_type: &str) -> Vec<serde_json::Value> {
        let config = Config::default();
        let preview = draft_campaign(&DraftCampaignParams {
            config: &config,
            customer_id: "123-456-7890",
            campaign_name: "Payload Test",
            daily_budget: 5.0,
            bidding_strategy: "MAXIMIZE_CONVERSIONS",
            target_cpa: None,
            target_roas: None,
            channel_type,
            ad_group_name: "AG",
            keywords: vec![],
            geo_target_ids: vec![],
            language_ids: vec![],
            status: None,
        })
        .unwrap();
        let plan_id = preview["plan_id"].as_str().unwrap_or_default();
        let plan = crate::safety::preview::get_plan(plan_id).expect("plan stored");
        plan.mutate_operations.clone()
    }

    #[test]
    fn test_draft_campaign_budget_not_shared() {
        // The API defaults explicitly_shared to TRUE, which breaks campaign-level
        // Smart Bidding (BIDDING_STRATEGY_TYPE_INCOMPATIBLE_WITH_SHARED_BUDGET).
        let ops = draft_ops_for_channel("SEARCH");
        let budget_create = ops
            .iter()
            .find_map(|op| op.pointer("/campaignBudgetOperation/create"))
            .expect("budget operation present");
        assert_eq!(budget_create["explicitlyShared"], json!(false));
    }

    #[test]
    fn test_draft_campaign_search_network_settings() {
        let ops = draft_ops_for_channel("SEARCH");
        let ns = ops
            .iter()
            .find_map(|op| op.pointer("/campaignOperation/create/networkSettings"))
            .expect("networkSettings present for SEARCH");
        assert_eq!(ns["targetGoogleSearch"], json!(true));
        assert_eq!(ns["targetContentNetwork"], json!(false));
    }

    #[test]
    fn test_draft_campaign_display_network_settings() {
        // A DISPLAY campaign with targetGoogleSearch=true is rejected with
        // OPERATION_NOT_PERMITTED_FOR_CONTEXT on network_settings.target_google_search.
        let ops = draft_ops_for_channel("DISPLAY");
        let ns = ops
            .iter()
            .find_map(|op| op.pointer("/campaignOperation/create/networkSettings"))
            .expect("networkSettings present for DISPLAY");
        assert_eq!(ns["targetGoogleSearch"], json!(false));
        assert_eq!(ns["targetSearchNetwork"], json!(false));
        assert_eq!(ns["targetContentNetwork"], json!(true));
    }

    #[test]
    fn test_draft_campaign_other_channels_omit_network_settings() {
        for channel in ["VIDEO", "PERFORMANCE_MAX", "SHOPPING"] {
            let ops = draft_ops_for_channel(channel);
            let create = ops
                .iter()
                .find_map(|op| op.pointer("/campaignOperation/create"))
                .expect("campaign operation present");
            assert!(
                create.get("networkSettings").is_none(),
                "networkSettings should be omitted for {}",
                channel
            );
        }
    }

    #[test]
    fn test_network_settings_for_channel() {
        assert!(network_settings_for_channel("SEARCH").is_some());
        assert!(network_settings_for_channel("DISPLAY").is_some());
        assert!(network_settings_for_channel("VIDEO").is_none());
        assert!(network_settings_for_channel("PERFORMANCE_MAX").is_none());
    }

    #[test]
    fn test_apply_bidding_strategy() {
        let mut campaign = json!({
            "name": "test",
            "status": "PAUSED"
        });

        apply_bidding_strategy(&mut campaign, "MAXIMIZE_CONVERSIONS", Some(5.0), None);
        assert!(campaign.get("maximizeConversions").is_some());

        let mut campaign2 = json!({"name": "test"});
        apply_bidding_strategy(&mut campaign2, "MANUAL_CPC", None, None);
        assert!(campaign2.get("manualCpc").is_some());
    }

    /// Every bidding scheme is a message with subfields, so the updateMask must
    /// name a leaf. Masking the scheme itself is rejected by the API with
    /// `FIELD_HAS_SUBFIELDS`.
    #[test]
    fn test_bidding_strategy_update_masks_are_leaf_fields() {
        let cases = [
            ("MANUAL_CPC", None, None, "manualCpc.enhancedCpcEnabled"),
            (
                "MAXIMIZE_CONVERSIONS",
                None,
                None,
                "maximizeConversions.targetCpaMicros",
            ),
            (
                "MAXIMIZE_CONVERSIONS",
                Some(18.0),
                None,
                "maximizeConversions.targetCpaMicros",
            ),
            (
                "MAXIMIZE_CONVERSION_VALUE",
                None,
                None,
                "maximizeConversionValue.targetRoas",
            ),
            ("TARGET_CPA", Some(18.0), None, "targetCpa.targetCpaMicros"),
            ("TARGET_ROAS", None, Some(3.0), "targetRoas.targetRoas"),
            (
                "TARGET_SPEND",
                None,
                None,
                "targetSpend.cpcBidCeilingMicros",
            ),
        ];

        for (strategy, cpa, roas, expected_mask) in cases {
            let mut campaign = json!({"resourceName": "customers/1/campaigns/2"});
            let mut mask = Vec::new();
            apply_bidding_strategy_update(&mut campaign, &mut mask, strategy, cpa, roas);

            assert_eq!(mask, vec![expected_mask.to_string()], "strategy {strategy}");
            assert!(
                mask.iter().all(|f| f.contains('.')),
                "{strategy}: mask must name a leaf field, got {mask:?}"
            );
        }
    }

    /// Manual CPC must not be sent as a bare `{}` — the masked leaf needs a value.
    #[test]
    fn test_manual_cpc_update_sets_masked_leaf() {
        let mut campaign = json!({"resourceName": "customers/1/campaigns/2"});
        let mut mask = Vec::new();
        apply_bidding_strategy_update(&mut campaign, &mut mask, "MANUAL_CPC", None, None);

        assert_eq!(campaign["manualCpc"]["enhancedCpcEnabled"], json!(false));
        assert!(campaign.get("biddingStrategyType").is_none());
    }

    /// The masked leaf must carry the caller's value, not merely exist.
    #[test]
    fn test_target_roas_update_sets_masked_value() {
        let mut campaign = json!({"resourceName": "customers/1/campaigns/2"});
        let mut mask = Vec::new();
        apply_bidding_strategy_update(&mut campaign, &mut mask, "TARGET_ROAS", None, Some(17.0));

        assert_eq!(campaign["targetRoas"]["targetRoas"], json!(17.0));
        assert_eq!(mask, vec!["targetRoas.targetRoas".to_string()]);
    }

    /// Maximize Conversions with no target still sends a leaf to mask (0 = no target).
    #[test]
    fn test_maximize_conversions_without_target_sends_zero_leaf() {
        let mut campaign = json!({"resourceName": "customers/1/campaigns/2"});
        let mut mask = Vec::new();
        apply_bidding_strategy_update(&mut campaign, &mut mask, "MAXIMIZE_CONVERSIONS", None, None);

        assert_eq!(
            campaign["maximizeConversions"]["targetCpaMicros"],
            json!("0")
        );
        assert_eq!(
            mask,
            vec!["maximizeConversions.targetCpaMicros".to_string()]
        );
    }

    /// Return the sole `campaignOperation` from a stored plan for inspection.
    fn campaign_update_op(preview: &serde_json::Value) -> serde_json::Value {
        let plan_id = preview["plan_id"].as_str().expect("plan_id present");
        let plan = crate::safety::preview::get_plan(plan_id).expect("plan stored");
        plan.mutate_operations
            .iter()
            .find(|op| op.get("campaignOperation").is_some())
            .expect("campaignOperation present")
            .clone()
    }

    #[test]
    fn test_set_geo_target_type_positive_presence() {
        let config = Config::default();
        let preview = set_campaign_geo_target_type(
            &config,
            "123-456-7890",
            "12345",
            Some(GeoTargetType::Presence),
            None,
        )
        .expect("ok");

        assert_eq!(preview["operation"], "set_campaign_geo_target_type");
        assert_eq!(preview["status"], "PENDING_CONFIRMATION");
        assert_eq!(preview["requires_double_confirm"], false);

        let op = campaign_update_op(&preview);
        assert_eq!(
            op["campaignOperation"]["update"]["resourceName"],
            "customers/1234567890/campaigns/12345"
        );
        assert_eq!(
            op["campaignOperation"]["update"]["geoTargetTypeSetting"]["positiveGeoTargetType"],
            "PRESENCE"
        );
        // Only the positive field was set: the negative must be absent.
        assert!(op["campaignOperation"]["update"]["geoTargetTypeSetting"]
            .get("negativeGeoTargetType")
            .is_none());
        assert_eq!(
            op["campaignOperation"]["updateMask"],
            "geoTargetTypeSetting.positiveGeoTargetType"
        );
    }

    #[test]
    fn test_set_geo_target_type_both_fields() {
        let config = Config::default();
        let preview = set_campaign_geo_target_type(
            &config,
            "1234567890",
            "999",
            Some(GeoTargetType::Presence),
            Some(GeoTargetType::PresenceOrInterest),
        )
        .expect("ok");

        let op = campaign_update_op(&preview);
        let setting = &op["campaignOperation"]["update"]["geoTargetTypeSetting"];
        assert_eq!(setting["positiveGeoTargetType"], "PRESENCE");
        assert_eq!(setting["negativeGeoTargetType"], "PRESENCE_OR_INTEREST");
        assert_eq!(
            op["campaignOperation"]["updateMask"],
            "geoTargetTypeSetting.positiveGeoTargetType,geoTargetTypeSetting.negativeGeoTargetType"
        );
    }

    #[test]
    fn test_set_geo_target_type_requires_at_least_one() {
        let config = Config::default();
        let err = set_campaign_geo_target_type(&config, "1234567890", "999", None, None)
            .expect_err("both None must be rejected");
        assert!(err.to_string().contains("No geo target type specified"));
    }

    #[test]
    fn test_set_geo_target_type_blocked_operation() {
        let mut config = Config::default();
        config.safety.blocked_operations = vec!["set_campaign_geo_target_type".to_string()];
        let err = set_campaign_geo_target_type(
            &config,
            "1234567890",
            "999",
            Some(GeoTargetType::Presence),
            None,
        )
        .expect_err("blocked operation rejected");
        assert!(err.to_string().contains("blocked"));
    }

    #[test]
    fn test_draft_campaign_keyword_final_url_sets_final_urls() {
        let config = Config::default();
        let preview = draft_campaign(&DraftCampaignParams {
            config: &config,
            customer_id: "1234567890",
            campaign_name: "C",
            daily_budget: 5.0,
            bidding_strategy: "MAXIMIZE_CONVERSIONS",
            target_cpa: None,
            target_roas: None,
            channel_type: "SEARCH",
            ad_group_name: "AG",
            keywords: vec![
                KeywordInput {
                    text: "routed".to_string(),
                    match_type: "EXACT".to_string(),
                    final_url: Some("https://example.com/routed".to_string()),
                },
                KeywordInput {
                    text: "inherit".to_string(),
                    match_type: "PHRASE".to_string(),
                    final_url: None,
                },
            ],
            geo_target_ids: vec![],
            language_ids: vec![],
            status: None,
        })
        .expect("ok");

        let plan_id = preview["plan_id"].as_str().expect("plan_id present");
        let plan = crate::safety::preview::get_plan(plan_id).expect("plan stored");
        let criteria: Vec<&serde_json::Value> = plan
            .mutate_operations
            .iter()
            .filter_map(|op| op.pointer("/adGroupCriterionOperation/create"))
            .collect();
        assert_eq!(criteria.len(), 2);

        let routed = criteria
            .iter()
            .find(|c| c["keyword"]["text"] == "routed")
            .expect("routed keyword present");
        assert_eq!(routed["finalUrls"], json!(["https://example.com/routed"]));

        let inherit = criteria
            .iter()
            .find(|c| c["keyword"]["text"] == "inherit")
            .expect("inherit keyword present");
        assert!(inherit.get("finalUrls").is_none());
    }

    #[test]
    fn test_draft_campaign_keyword_invalid_final_url_rejected() {
        let config = Config::default();
        let err = draft_campaign(&DraftCampaignParams {
            config: &config,
            customer_id: "1234567890",
            campaign_name: "C",
            daily_budget: 5.0,
            bidding_strategy: "MAXIMIZE_CONVERSIONS",
            target_cpa: None,
            target_roas: None,
            channel_type: "SEARCH",
            ad_group_name: "AG",
            keywords: vec![KeywordInput {
                text: "bad".to_string(),
                match_type: "EXACT".to_string(),
                final_url: Some("not-a-url".to_string()),
            }],
            geo_target_ids: vec![],
            language_ids: vec![],
            status: None,
        })
        .expect_err("invalid final_url rejected");
        assert!(err.to_string().contains("http(s) URL"));
    }

    #[test]
    fn test_update_campaign_enable_ai_max_false() {
        let config = Config::default();
        let preview = update_campaign(&UpdateCampaignParams {
            config: &config,
            customer_id: "123-456-7890",
            campaign_id: "24250701240",
            name: None,
            bidding_strategy: None,
            portfolio_bidding_strategy_id: None,
            target_cpa: None,
            target_roas: None,
            daily_budget: None,
            budget_resource_name: None,
            geo_target_ids: vec![],
            language_ids: vec![],
            enable_ai_max: Some(false),
            asset_automation_settings: vec![],
        })
        .expect("ok");

        assert_eq!(preview["operation"], "update_campaign");
        assert_eq!(preview["changes"]["enable_ai_max"], json!(false));

        let op = campaign_update_op(&preview);
        assert_eq!(
            op["campaignOperation"]["update"]["resourceName"],
            "customers/1234567890/campaigns/24250701240"
        );
        assert_eq!(
            op["campaignOperation"]["update"]["aiMaxSetting"]["enableAiMax"],
            json!(false)
        );
        assert_eq!(
            op["campaignOperation"]["updateMask"],
            "aiMaxSetting.enableAiMax"
        );
    }

    #[test]
    fn test_update_campaign_name_portfolio_bidding_and_asset_automation_merged() {
        let config = Config::default();
        let preview = update_campaign(&UpdateCampaignParams {
            config: &config,
            customer_id: "123-456-7890",
            campaign_id: "555",
            name: Some("G02-Flagship"),
            bidding_strategy: None,
            portfolio_bidding_strategy_id: Some("987654"),
            target_cpa: None,
            target_roas: None,
            daily_budget: None,
            budget_resource_name: None,
            geo_target_ids: vec![],
            language_ids: vec![],
            enable_ai_max: Some(true),
            asset_automation_settings: vec![
                AssetAutomationSettingInput {
                    asset_automation_type: "text_asset_automation".to_string(),
                    asset_automation_status: "opted_out".to_string(),
                },
                AssetAutomationSettingInput {
                    asset_automation_type: "FINAL_URL_EXPANSION_TEXT_ASSET_AUTOMATION".to_string(),
                    asset_automation_status: "OPTED_OUT".to_string(),
                },
            ],
        })
        .expect("ok");

        let plan_id = preview["plan_id"].as_str().expect("plan_id present");
        let plan = crate::safety::preview::get_plan(plan_id).expect("plan stored");
        let campaign_ops: Vec<&serde_json::Value> = plan
            .mutate_operations
            .iter()
            .filter(|op| op.get("campaignOperation").is_some())
            .collect();
        assert_eq!(campaign_ops.len(), 1);

        let update = &campaign_ops[0]["campaignOperation"]["update"];
        assert_eq!(update["name"], "G02-Flagship");
        assert_eq!(
            update["biddingStrategy"],
            "customers/1234567890/biddingStrategies/987654"
        );
        assert_eq!(update["aiMaxSetting"]["enableAiMax"], json!(true));
        assert_eq!(
            update["assetAutomationSettings"],
            json!([
                {
                    "assetAutomationType": "TEXT_ASSET_AUTOMATION",
                    "assetAutomationStatus": "OPTED_OUT"
                },
                {
                    "assetAutomationType": "FINAL_URL_EXPANSION_TEXT_ASSET_AUTOMATION",
                    "assetAutomationStatus": "OPTED_OUT"
                }
            ])
        );
        assert_eq!(
            campaign_ops[0]["campaignOperation"]["updateMask"],
            "name,biddingStrategy,aiMaxSetting.enableAiMax,assetAutomationSettings"
        );
    }

    #[test]
    fn test_update_campaign_portfolio_bidding_accepts_full_resource_name() {
        let config = Config::default();
        let preview = update_campaign(&UpdateCampaignParams {
            config: &config,
            customer_id: "1234567890",
            campaign_id: "555",
            name: None,
            bidding_strategy: None,
            portfolio_bidding_strategy_id: Some("customers/1234567890/biddingStrategies/777888"),
            target_cpa: None,
            target_roas: None,
            daily_budget: None,
            budget_resource_name: None,
            geo_target_ids: vec![],
            language_ids: vec![],
            enable_ai_max: None,
            asset_automation_settings: vec![],
        })
        .expect("ok");

        let op = campaign_update_op(&preview);
        assert_eq!(
            op["campaignOperation"]["update"]["biddingStrategy"],
            "customers/1234567890/biddingStrategies/777888"
        );
        assert_eq!(op["campaignOperation"]["updateMask"], "biddingStrategy");
    }

    #[test]
    fn test_update_campaign_rejects_conflicting_bidding_and_invalid_inputs() {
        let config = Config::default();

        // Standard + portfolio bidding conflict
        let err = update_campaign(&UpdateCampaignParams {
            config: &config,
            customer_id: "1234567890",
            campaign_id: "555",
            name: None,
            bidding_strategy: Some("MAXIMIZE_CONVERSIONS"),
            portfolio_bidding_strategy_id: Some("999"),
            target_cpa: None,
            target_roas: None,
            daily_budget: None,
            budget_resource_name: None,
            geo_target_ids: vec![],
            language_ids: vec![],
            enable_ai_max: None,
            asset_automation_settings: vec![],
        })
        .expect_err("mutually exclusive bidding strategies must fail");
        assert!(err.to_string().contains("portfolio_bidding_strategy_id"));

        // Portfolio + target_cpa conflict
        let err = update_campaign(&UpdateCampaignParams {
            config: &config,
            customer_id: "1234567890",
            campaign_id: "555",
            name: None,
            bidding_strategy: None,
            portfolio_bidding_strategy_id: Some("999"),
            target_cpa: Some(25.0),
            target_roas: None,
            daily_budget: None,
            budget_resource_name: None,
            geo_target_ids: vec![],
            language_ids: vec![],
            enable_ai_max: None,
            asset_automation_settings: vec![],
        })
        .expect_err("target_cpa with portfolio strategy must fail");
        assert!(err.to_string().contains("target_cpa"));

        // Empty name
        let err = update_campaign(&UpdateCampaignParams {
            config: &config,
            customer_id: "1234567890",
            campaign_id: "555",
            name: Some("   "),
            bidding_strategy: None,
            portfolio_bidding_strategy_id: None,
            target_cpa: None,
            target_roas: None,
            daily_budget: None,
            budget_resource_name: None,
            geo_target_ids: vec![],
            language_ids: vec![],
            enable_ai_max: None,
            asset_automation_settings: vec![],
        })
        .expect_err("blank name must fail");
        assert!(err.to_string().contains("Campaign name must not be empty"));

        // Invalid portfolio bidding ID
        let err = update_campaign(&UpdateCampaignParams {
            config: &config,
            customer_id: "1234567890",
            campaign_id: "555",
            name: None,
            bidding_strategy: None,
            portfolio_bidding_strategy_id: Some("customers/1234567890/campaigns/555"),
            target_cpa: None,
            target_roas: None,
            daily_budget: None,
            budget_resource_name: None,
            geo_target_ids: vec![],
            language_ids: vec![],
            enable_ai_max: None,
            asset_automation_settings: vec![],
        })
        .expect_err("malformed portfolio resource must fail");
        assert!(err
            .to_string()
            .contains("Invalid portfolio_bidding_strategy_id"));

        // Invalid asset automation status
        let err = update_campaign(&UpdateCampaignParams {
            config: &config,
            customer_id: "1234567890",
            campaign_id: "555",
            name: None,
            bidding_strategy: None,
            portfolio_bidding_strategy_id: None,
            target_cpa: None,
            target_roas: None,
            daily_budget: None,
            budget_resource_name: None,
            geo_target_ids: vec![],
            language_ids: vec![],
            enable_ai_max: None,
            asset_automation_settings: vec![AssetAutomationSettingInput {
                asset_automation_type: "TEXT_ASSET_AUTOMATION".to_string(),
                asset_automation_status: "DISABLED".to_string(),
            }],
        })
        .expect_err("invalid status must fail");
        assert!(err.to_string().contains("OPTED_IN or OPTED_OUT"));
    }

    #[test]
    fn test_update_campaign_blocked() {
        let mut config = Config::default();
        config.safety.blocked_operations = vec!["update_campaign".to_string()];
        let err = update_campaign(&UpdateCampaignParams {
            config: &config,
            customer_id: "1234567890",
            campaign_id: "555",
            name: Some("Renamed"),
            bidding_strategy: None,
            portfolio_bidding_strategy_id: None,
            target_cpa: None,
            target_roas: None,
            daily_budget: None,
            budget_resource_name: None,
            geo_target_ids: vec![],
            language_ids: vec![],
            enable_ai_max: None,
            asset_automation_settings: vec![],
        })
        .expect_err("blocked operation must fail");
        assert!(err.to_string().contains("blocked"));
    }

    #[test]
    fn test_update_shared_budget_success_and_resource_normalization() {
        let mut config = Config::default();
        config.safety.max_daily_budget = 500.0;

        // Bare numeric budget ID with both amount and name
        let preview = update_shared_budget(&UpdateSharedBudgetParams {
            config: &config,
            customer_id: "123-456-7890",
            budget_id: "987654321",
            daily_budget: Some(150.0),
            name: Some("Shared Search Budget"),
        })
        .expect("update_shared_budget succeeds");

        assert_eq!(preview["operation"], "update_shared_budget");
        assert_eq!(preview["entity_type"], "campaign_budget");
        assert_eq!(preview["entity_id"], "987654321");
        assert_eq!(preview["changes"]["daily_budget"], 150.0);
        assert_eq!(preview["changes"]["name"], "Shared Search Budget");

        let plan_id = preview["plan_id"].as_str().expect("plan_id");
        let plan = crate::safety::preview::get_plan(plan_id).expect("plan stored");
        assert_eq!(
            plan.mutate_operations[0]["campaignBudgetOperation"]["update"]["resourceName"],
            "customers/1234567890/campaignBudgets/987654321"
        );
        assert_eq!(
            plan.mutate_operations[0]["campaignBudgetOperation"]["update"]["amountMicros"],
            "150000000"
        );
        assert_eq!(
            plan.mutate_operations[0]["campaignBudgetOperation"]["update"]["name"],
            "Shared Search Budget"
        );
        assert_eq!(
            plan.mutate_operations[0]["campaignBudgetOperation"]["updateMask"],
            "amountMicros,name"
        );
        crate::safety::preview::remove_plan(plan_id);

        // Full resource name accepted
        let preview2 = update_shared_budget(&UpdateSharedBudgetParams {
            config: &config,
            customer_id: "1234567890",
            budget_id: "customers/1234567890/campaignBudgets/987654321",
            daily_budget: Some(200.0),
            name: None,
        })
        .expect("full budget resource name succeeds");
        let pid2 = preview2["plan_id"].as_str().expect("plan_id");
        let plan2 = crate::safety::preview::get_plan(pid2).expect("plan stored");
        assert_eq!(
            plan2.mutate_operations[0]["campaignBudgetOperation"]["updateMask"],
            "amountMicros"
        );
        crate::safety::preview::remove_plan(pid2);
    }

    #[test]
    fn test_update_shared_budget_validation_safety_and_blocked() {
        let mut config = Config::default();
        config.safety.max_daily_budget = 500.0;

        // No fields specified
        let err = update_shared_budget(&UpdateSharedBudgetParams {
            config: &config,
            customer_id: "1234567890",
            budget_id: "987654321",
            daily_budget: None,
            name: None,
        })
        .expect_err("empty update must fail");
        let msg = err.to_string();
        assert!(msg.contains("No changes specified"));

        // Non-positive budget
        let res = update_shared_budget(&UpdateSharedBudgetParams {
            config: &config,
            customer_id: "1234567890",
            budget_id: "987654321",
            daily_budget: Some(0.0),
            name: None,
        });
        assert!(res.is_err());

        // Exceeds safety max_daily_budget
        let err = update_shared_budget(&UpdateSharedBudgetParams {
            config: &config,
            customer_id: "1234567890",
            budget_id: "987654321",
            daily_budget: Some(600.0),
            name: None,
        })
        .expect_err("exceeding cap must fail");
        let msg = err.to_string();
        assert!(msg.contains("exceeds maximum"));

        // Cross-customer resource mismatch
        let err = update_shared_budget(&UpdateSharedBudgetParams {
            config: &config,
            customer_id: "1234567890",
            budget_id: "customers/9999999999/campaignBudgets/123",
            daily_budget: Some(100.0),
            name: None,
        })
        .expect_err("mismatched customer must fail");
        let msg = err.to_string();
        assert!(msg.contains("belongs to customer"));

        // Empty name
        let res = update_shared_budget(&UpdateSharedBudgetParams {
            config: &config,
            customer_id: "1234567890",
            budget_id: "987654321",
            daily_budget: None,
            name: Some("   "),
        });
        assert!(res.is_err());

        // Blocked
        config.safety.blocked_operations = vec!["update_shared_budget".to_string()];
        let err = update_shared_budget(&UpdateSharedBudgetParams {
            config: &config,
            customer_id: "1234567890",
            budget_id: "987654321",
            daily_budget: Some(100.0),
            name: None,
        })
        .expect_err("blocked op must fail");
        let msg = err.to_string();
        assert!(msg.contains("blocked"));
    }
}
