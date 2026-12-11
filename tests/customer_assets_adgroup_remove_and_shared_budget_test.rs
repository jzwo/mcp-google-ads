//! Black-box coverage for `link_assets_to_customer`,
//! `remove_ad_group_extension`, `remove_ad_group_extensions`, and
//! `update_shared_budget`.

mod common;

use mcp_google_ads::error::McpGoogleAdsError;
use mcp_google_ads::safety::preview::{get_plan, remove_plan};
use mcp_google_ads::tools::assets::{link_assets_to_customer, CustomerAssetLinkInput};
use mcp_google_ads::tools::campaigns_write::{update_shared_budget, UpdateSharedBudgetParams};
use mcp_google_ads::tools::confirm::{confirm_and_apply, ConfirmApplyInput};
use mcp_google_ads::tools::extensions_write::{
    remove_ad_group_extension, remove_ad_group_extensions, AdGroupExtensionRemoveInput,
};
use mcp_google_ads::{
    LinkAssetsToCustomerToolParams, RemoveAdGroupExtensionToolParams,
    RemoveAdGroupExtensionsToolParams, UpdateSharedBudgetToolParams,
};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

#[test]
fn pr3_tool_params_deserialize_and_reject_unknown_fields() {
    let cust = serde_json::from_value::<LinkAssetsToCustomerToolParams>(json!({
        "links": [
            { "asset_id": "555001", "field_type": "SITELINK" },
            { "asset_id": "555002", "field_type": "BUSINESS_NAME" }
        ]
    }))
    .expect("link_assets_to_customer deserializes");
    assert_eq!(cust.links.len(), 2);

    let bad_cust = serde_json::from_value::<LinkAssetsToCustomerToolParams>(json!({
        "links": [
            { "asset_id": "555001", "field_type": "SITELINK", "campaign_id": "1" }
        ]
    }));
    assert!(bad_cust.is_err());

    let rm_single = serde_json::from_value::<RemoveAdGroupExtensionToolParams>(json!({
        "ad_group_id": "199897746883",
        "asset_id": "423613700764",
        "field_type": "SITELINK"
    }))
    .expect("remove_ad_group_extension deserializes");
    assert_eq!(rm_single.ad_group_id, "199897746883");

    let bad_rm_single = serde_json::from_value::<RemoveAdGroupExtensionToolParams>(json!({
        "ad_group_id": "199897746883",
        "asset_id": "423613700764",
        "field_type": "SITELINK",
        "extra": true
    }));
    assert!(bad_rm_single.is_err());

    let rm_batch = serde_json::from_value::<RemoveAdGroupExtensionsToolParams>(json!({
        "links": [
            { "ad_group_id": "199897746883", "asset_id": "423613700764", "field_type": "SITELINK" }
        ]
    }))
    .expect("remove_ad_group_extensions deserializes");
    assert_eq!(rm_batch.links.len(), 1);

    let bad_rm_batch = serde_json::from_value::<RemoveAdGroupExtensionsToolParams>(json!({
        "links": [
            {
                "ad_group_id": "199897746883",
                "asset_id": "423613700764",
                "field_type": "SITELINK",
                "unknown": 1
            }
        ]
    }));
    assert!(bad_rm_batch.is_err());

    let budget = serde_json::from_value::<UpdateSharedBudgetToolParams>(json!({
        "budget_id": "987654321",
        "daily_budget": 150.0,
        "name": "Shared Search Budget"
    }))
    .expect("update_shared_budget deserializes");
    assert_eq!(budget.budget_id, "987654321");

    let bad_budget = serde_json::from_value::<UpdateSharedBudgetToolParams>(json!({
        "budget_id": "987654321",
        "amount_micros": 100
    }));
    assert!(bad_budget.is_err());
}

#[tokio::test]
async fn pr3_operations_apply_cleanly_through_confirm_and_apply() {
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

    // 1. link_assets_to_customer
    let p1 = link_assets_to_customer(
        &config,
        "1234567890",
        &[
            CustomerAssetLinkInput {
                asset_id: "555001".to_string(),
                field_type: "SITELINK".to_string(),
            },
            CustomerAssetLinkInput {
                asset_id: "555002".to_string(),
                field_type: "BUSINESS_NAME".to_string(),
            },
        ],
    )
    .expect("link_assets_to_customer preview");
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
    .expect("link_assets_to_customer applies");
    assert_eq!(res1["status"], "APPLIED");

    // 2. remove_ad_group_extension enforces double confirm, then applies
    let p2 = remove_ad_group_extension(
        &config,
        "1234567890",
        "199897746883",
        "423613700764",
        "SITELINK",
    )
    .expect("remove_ad_group_extension preview");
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
    .expect_err("single ad group removal must require double confirm");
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
    .expect("remove_ad_group_extension applies with confirmed_twice");
    assert_eq!(res2["status"], "APPLIED");

    // 3. remove_ad_group_extensions batch enforces double confirm, then applies
    let p3 = remove_ad_group_extensions(
        &config,
        "1234567890",
        &[
            AdGroupExtensionRemoveInput {
                ad_group_id: "199897746883".to_string(),
                asset_id: "423613700765".to_string(),
                field_type: "SITELINK".to_string(),
            },
            AdGroupExtensionRemoveInput {
                ad_group_id: "199897746883".to_string(),
                asset_id: "423613700766".to_string(),
                field_type: "SITELINK".to_string(),
            },
        ],
    )
    .expect("remove_ad_group_extensions preview");
    let pid3 = p3["plan_id"].as_str().expect("plan_id").to_string();
    let blocked_batch = confirm_and_apply(
        &config,
        ConfirmApplyInput {
            plan_id: pid3.clone(),
            dry_run: false,
            confirmed_twice: false,
            ..Default::default()
        },
    )
    .await
    .expect_err("batch ad group removal must require double confirm");
    assert!(matches!(
        blocked_batch,
        McpGoogleAdsError::DoubleConfirmRequired
    ));

    let res3 = confirm_and_apply(
        &config,
        ConfirmApplyInput {
            plan_id: pid3.clone(),
            dry_run: false,
            confirmed_twice: true,
            ..Default::default()
        },
    )
    .await
    .expect("remove_ad_group_extensions applies");
    assert_eq!(res3["status"], "APPLIED");

    // 4. update_shared_budget
    let p4 = update_shared_budget(&UpdateSharedBudgetParams {
        config: &config,
        customer_id: "1234567890",
        budget_id: "987654321",
        daily_budget: Some(150.0),
        name: Some("Shared Search Budget"),
    })
    .expect("update_shared_budget preview");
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
    .expect("update_shared_budget applies");
    assert_eq!(res4["status"], "APPLIED");

    // Verify all 4 HTTP payloads sent to googleAds:mutate
    let requests = mock.received_requests().await.expect("requests recorded");
    assert_eq!(requests.len(), 4);

    let b0: serde_json::Value = requests[0].body_json().expect("json");
    assert_eq!(b0["mutateOperations"].as_array().expect("arr").len(), 2);
    assert_eq!(
        b0["mutateOperations"][0]["customerAssetOperation"]["create"]["asset"],
        "customers/1234567890/assets/555001"
    );
    assert_eq!(
        b0["mutateOperations"][1]["customerAssetOperation"]["create"]["fieldType"],
        "BUSINESS_NAME"
    );

    let b1: serde_json::Value = requests[1].body_json().expect("json");
    assert_eq!(
        b1["mutateOperations"][0]["adGroupAssetOperation"]["remove"],
        "customers/1234567890/adGroupAssets/199897746883~423613700764~SITELINK"
    );

    let b2: serde_json::Value = requests[2].body_json().expect("json");
    assert_eq!(b2["mutateOperations"].as_array().expect("arr").len(), 2);
    assert_eq!(
        b2["mutateOperations"][1]["adGroupAssetOperation"]["remove"],
        "customers/1234567890/adGroupAssets/199897746883~423613700766~SITELINK"
    );

    let b3: serde_json::Value = requests[3].body_json().expect("json");
    assert_eq!(
        b3["mutateOperations"][0]["campaignBudgetOperation"]["update"]["resourceName"],
        "customers/1234567890/campaignBudgets/987654321"
    );
    assert_eq!(
        b3["mutateOperations"][0]["campaignBudgetOperation"]["update"]["amountMicros"],
        "150000000"
    );
    assert_eq!(
        b3["mutateOperations"][0]["campaignBudgetOperation"]["updateMask"],
        "amountMicros,name"
    );

    std::env::remove_var("GOOGLE_ADS_API_BASE_URL");
    remove_plan(&pid1);
    remove_plan(&pid2);
    remove_plan(&pid3);
    remove_plan(&pid4);
}
