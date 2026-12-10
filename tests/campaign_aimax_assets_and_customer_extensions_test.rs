//! Black-box coverage for extended `update_campaign` fields (name, portfolio
//! bidding strategy, AI Max toggle, asset automation settings),
//! `remove_customer_extension`, `link_asset_to_campaign`, and
//! `link_asset_to_ad_group`.

mod common;

use mcp_google_ads::error::McpGoogleAdsError;
use mcp_google_ads::safety::preview::{get_plan, remove_plan};
use mcp_google_ads::tools::assets::{link_asset_to_ad_group, link_asset_to_campaign};
use mcp_google_ads::tools::campaigns_write::{
    update_campaign, AssetAutomationSettingInput, UpdateCampaignParams,
};
use mcp_google_ads::tools::confirm::{confirm_and_apply, ConfirmApplyInput};
use mcp_google_ads::tools::extensions_write::remove_customer_extension;
use mcp_google_ads::{
    LinkAssetToAdGroupToolParams, LinkAssetToCampaignToolParams,
    RemoveCustomerExtensionToolParams, UpdateCampaignToolParams,
};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

#[test]
fn new_tool_params_deserialize_and_reject_unknown_fields() {
    let update = serde_json::from_value::<UpdateCampaignToolParams>(json!({
        "campaign_id": "24250701240",
        "name": "G01-Brand",
        "portfolio_bidding_strategy_id": "999888",
        "enable_ai_max": false,
        "asset_automation_settings": [
            {
                "asset_automation_type": "TEXT_ASSET_AUTOMATION",
                "asset_automation_status": "OPTED_OUT"
            }
        ]
    }))
    .expect("extended update_campaign params deserialize");
    assert_eq!(update.enable_ai_max, Some(false));
    assert_eq!(update.name.as_deref(), Some("G01-Brand"));
    assert_eq!(
        update.portfolio_bidding_strategy_id.as_deref(),
        Some("999888")
    );

    let bad_update = serde_json::from_value::<UpdateCampaignToolParams>(json!({
        "campaign_id": "123",
        "ai_max": false
    }));
    assert!(
        bad_update.is_err(),
        "unknown field on UpdateCampaignToolParams must be rejected"
    );

    let rm = serde_json::from_value::<RemoveCustomerExtensionToolParams>(json!({
        "asset_id": "423613700764",
        "field_type": "SITELINK"
    }))
    .expect("remove_customer_extension params deserialize");
    assert_eq!(rm.asset_id, "423613700764");
    let bad_rm = serde_json::from_value::<RemoveCustomerExtensionToolParams>(json!({
        "asset_id": "423613700764",
        "field_type": "SITELINK",
        "campaign_id": "123"
    }));
    assert!(bad_rm.is_err());

    let camp_link = serde_json::from_value::<LinkAssetToCampaignToolParams>(json!({
        "campaign_id": "24250704150",
        "asset_id": "443105282243",
        "field_type": "AD_IMAGE"
    }))
    .expect("link_asset_to_campaign params deserialize");
    assert_eq!(camp_link.field_type, "AD_IMAGE");
    let bad_camp_link = serde_json::from_value::<LinkAssetToCampaignToolParams>(json!({
        "campaign_id": "1",
        "asset_id": "2",
        "field_type": "AD_IMAGE",
        "extra": true
    }));
    assert!(bad_camp_link.is_err());

    let ag_link = serde_json::from_value::<LinkAssetToAdGroupToolParams>(json!({
        "ad_group_id": "199897746883",
        "asset_id": "443105282243",
        "field_type": "AD_IMAGE"
    }))
    .expect("link_asset_to_ad_group params deserialize");
    assert_eq!(ag_link.ad_group_id, "199897746883");
    let bad_ag_link = serde_json::from_value::<LinkAssetToAdGroupToolParams>(json!({
        "ad_group_id": "1",
        "asset_id": "2",
        "field_type": "AD_IMAGE",
        "extra": true
    }));
    assert!(bad_ag_link.is_err());
}

#[tokio::test]
async fn new_operations_apply_cleanly_through_confirm_and_apply() {
    let mock = wiremock::MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v25/customers/1234567890/googleAds:mutate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "mutateOperationResponses": [{}]
        })))
        .expect(4)
        .mount(&mock)
        .await;

    std::env::set_var("GOOGLE_ADS_API_BASE_URL", format!("{}/v25", mock.uri()));
    let config = common::test_config();

    // 1. update_campaign (disable AI Max + opt out of text automation)
    let p1 = update_campaign(&UpdateCampaignParams {
        config: &config,
        customer_id: "1234567890",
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
        asset_automation_settings: vec![AssetAutomationSettingInput {
            asset_automation_type: "TEXT_ASSET_AUTOMATION".to_string(),
            asset_automation_status: "OPTED_OUT".to_string(),
        }],
    })
    .expect("update_campaign preview");
    let pid1 = p1["plan_id"].as_str().expect("plan_id").to_string();
    let res1 = confirm_and_apply(
        &config,
        ConfirmApplyInput {
            plan_id: pid1.clone(),
            dry_run: false,
            ..Default::default()
        },
    )
    .await
    .expect("update_campaign applies");
    assert_eq!(res1["status"], "APPLIED");

    // 2. remove_customer_extension enforces double confirm, then applies
    let p2 = remove_customer_extension(&config, "1234567890", "423613700764", "SITELINK")
        .expect("remove_customer_extension preview");
    let pid2 = p2["plan_id"].as_str().expect("plan_id").to_string();
    let blocked = confirm_and_apply(
        &config,
        ConfirmApplyInput {
            plan_id: pid2.clone(),
            dry_run: false,
            confirmed_twice: false,
            ..Default::default()
        },
    )
    .await
    .expect_err("must require double confirm");
    assert!(matches!(blocked, McpGoogleAdsError::DoubleConfirmRequired));
    assert!(get_plan(&pid2).is_some());

    let res2 = confirm_and_apply(
        &config,
        ConfirmApplyInput {
            plan_id: pid2.clone(),
            dry_run: false,
            confirmed_twice: true,
            ..Default::default()
        },
    )
    .await
    .expect("remove_customer_extension applies with confirmed_twice");
    assert_eq!(res2["status"], "APPLIED");

    // 3. link_asset_to_campaign
    let r3 = link_asset_to_campaign(&config, "1234567890", "24250704150", "443105", "AD_IMAGE");
    let p3 = r3.expect("link_asset_to_campaign preview");
    let pid3 = p3["plan_id"].as_str().expect("plan_id").to_string();
    let res3 = confirm_and_apply(
        &config,
        ConfirmApplyInput {
            plan_id: pid3.clone(),
            dry_run: false,
            ..Default::default()
        },
    )
    .await
    .expect("link_asset_to_campaign applies");
    assert_eq!(res3["status"], "APPLIED");

    // 4. link_asset_to_ad_group
    let r4 = link_asset_to_ad_group(&config, "1234567890", "199897746883", "443105", "AD_IMAGE");
    let p4 = r4.expect("link_asset_to_ad_group preview");
    let pid4 = p4["plan_id"].as_str().expect("plan_id").to_string();
    let res4 = confirm_and_apply(
        &config,
        ConfirmApplyInput {
            plan_id: pid4.clone(),
            dry_run: false,
            ..Default::default()
        },
    )
    .await
    .expect("link_asset_to_ad_group applies");
    assert_eq!(res4["status"], "APPLIED");

    // Verify all 4 HTTP payloads sent to googleAds:mutate
    let requests = mock.received_requests().await.expect("requests recorded");
    assert_eq!(requests.len(), 4);

    let b0: serde_json::Value = requests[0].body_json().expect("json");
    assert_eq!(
        b0["mutateOperations"][0]["campaignOperation"]["update"]["aiMaxSetting"]["enableAiMax"],
        json!(false)
    );
    assert_eq!(
        b0["mutateOperations"][0]["campaignOperation"]["updateMask"],
        "aiMaxSetting.enableAiMax,assetAutomationSettings"
    );

    let b1: serde_json::Value = requests[1].body_json().expect("json");
    assert_eq!(
        b1["mutateOperations"][0]["customerAssetOperation"]["remove"],
        "customers/1234567890/customerAssets/423613700764~SITELINK"
    );

    let b2: serde_json::Value = requests[2].body_json().expect("json");
    assert_eq!(
        b2["mutateOperations"][0]["campaignAssetOperation"]["create"]["fieldType"],
        "AD_IMAGE"
    );

    let b3: serde_json::Value = requests[3].body_json().expect("json");
    assert_eq!(
        b3["mutateOperations"][0]["adGroupAssetOperation"]["create"]["fieldType"],
        "AD_IMAGE"
    );

    std::env::remove_var("GOOGLE_ADS_API_BASE_URL");
    remove_plan(&pid1);
    remove_plan(&pid2);
    remove_plan(&pid3);
    remove_plan(&pid4);
}
