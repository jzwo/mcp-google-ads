//! Black-box coverage for `upload_image_asset` `file_path` support,
//! `upload_image_assets` batch uploads, `link_assets_to_campaign`, and
//! `link_assets_to_ad_group`.

mod common;

use std::fs;

use mcp_google_ads::safety::preview::remove_plan;
use mcp_google_ads::tools::assets::{
    link_assets_to_ad_group, link_assets_to_campaign, upload_image_asset_from_input,
    upload_image_assets, AdGroupAssetLinkInput, CampaignAssetLinkInput, ImageAssetInput,
};
use mcp_google_ads::tools::confirm::{confirm_and_apply, ConfirmApplyInput};
use mcp_google_ads::{
    LinkAssetsToAdGroupToolParams, LinkAssetsToCampaignToolParams, UploadImageAssetToolParams,
    UploadImageAssetsToolParams,
};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

#[test]
fn image_and_batch_asset_params_deserialize_and_reject_unknown_fields() {
    let single_fp = serde_json::from_value::<UploadImageAssetToolParams>(json!({
        "asset_name": "01_Machinery_1x1",
        "file_path": "/tmp/01.jpg"
    }))
    .expect("upload_image_asset with file_path deserializes");
    assert_eq!(single_fp.file_path.as_deref(), Some("/tmp/01.jpg"));
    assert!(single_fp.image_data_base64.is_none());

    let single_b64 = serde_json::from_value::<UploadImageAssetToolParams>(json!({
        "asset_name": "Legacy_Logo",
        "image_data_base64": "iVBORw0KGgoAAAANS"
    }))
    .expect("upload_image_asset with base64 stays backwards-compatible");
    assert_eq!(
        single_b64.image_data_base64.as_deref(),
        Some("iVBORw0KGgoAAAANS")
    );
    assert!(single_b64.file_path.is_none());

    assert!(serde_json::from_value::<UploadImageAssetToolParams>(json!({
        "asset_name": "Bad",
        "path": "/tmp/01.jpg"
    }))
    .is_err());

    let batch_img = serde_json::from_value::<UploadImageAssetsToolParams>(json!({
        "images": [
            { "asset_name": "01", "file_path": "/tmp/01.jpg" },
            { "asset_name": "02", "image_data_base64": "Zm9v" }
        ]
    }))
    .expect("upload_image_assets deserializes");
    assert_eq!(batch_img.images.len(), 2);

    assert!(
        serde_json::from_value::<UploadImageAssetsToolParams>(json!({
            "images": [
                { "asset_name": "01", "file_path": "/tmp/01.jpg", "extra": 1 }
            ]
        }))
        .is_err()
    );

    let batch_camp = serde_json::from_value::<LinkAssetsToCampaignToolParams>(json!({
        "links": [
            { "campaign_id": "111", "asset_id": "222", "field_type": "AD_IMAGE" }
        ]
    }))
    .expect("link_assets_to_campaign deserializes");
    assert_eq!(batch_camp.links.len(), 1);

    assert!(
        serde_json::from_value::<LinkAssetsToCampaignToolParams>(json!({
            "links": [
                { "campaign_id": "111", "asset_id": "222", "field_type": "AD_IMAGE", "bad": true }
            ]
        }))
        .is_err()
    );

    let batch_ag = serde_json::from_value::<LinkAssetsToAdGroupToolParams>(json!({
        "links": [
            { "ad_group_id": "333", "asset_id": "222", "field_type": "AD_IMAGE" }
        ]
    }))
    .expect("link_assets_to_ad_group deserializes");
    assert_eq!(batch_ag.links.len(), 1);

    assert!(
        serde_json::from_value::<LinkAssetsToAdGroupToolParams>(json!({
            "links": [
                { "ad_group_id": "333", "asset_id": "222", "field_type": "AD_IMAGE", "bad": true }
            ]
        }))
        .is_err()
    );
}

#[tokio::test]
async fn file_path_and_batch_asset_operations_apply_cleanly() {
    let mock = wiremock::MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v25/customers/1234567890/googleAds:mutate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "mutateOperationResponses": [
                { "assetResult": { "resourceName": "customers/1234567890/assets/9001" } },
                { "assetResult": { "resourceName": "customers/1234567890/assets/9002" } }
            ]
        })))
        .expect(4)
        .mount(&mock)
        .await;

    std::env::set_var("GOOGLE_ADS_API_BASE_URL", format!("{}/v25", mock.uri()));
    let config = common::test_config();

    let jpg_bytes: [u8; 6] = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    let png_bytes: [u8; 9] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00];
    let jpg_path = std::env::temp_dir().join(format!(
        "mcp_google_ads_it_{}_{}.jpg",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let png_path = std::env::temp_dir().join(format!(
        "mcp_google_ads_it_{}_{}.png",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    fs::write(&jpg_path, jpg_bytes).expect("write jpg");
    fs::write(&png_path, png_bytes).expect("write png");
    let jpg_str = jpg_path.to_string_lossy().to_string();
    let png_str = png_path.to_string_lossy().to_string();

    // 1. Single upload via file_path
    let p1 = upload_image_asset_from_input(
        &config,
        "1234567890",
        "Single_Expo_JPG",
        None,
        Some(&jpg_str),
    )
    .expect("single file_path preview");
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
    .expect("single upload applies");
    assert_eq!(res1["status"], "APPLIED");

    // 2. Batch upload 2 local images in one atomic request
    let p2 = upload_image_assets(
        &config,
        "1234567890",
        &[
            ImageAssetInput {
                asset_name: "Batch_01_JPG".to_string(),
                file_path: Some(jpg_str),
                image_data_base64: None,
            },
            ImageAssetInput {
                asset_name: "Batch_02_PNG".to_string(),
                file_path: Some(png_str),
                image_data_base64: None,
            },
        ],
    )
    .expect("batch upload preview");
    let pid2 = p2["plan_id"].as_str().expect("plan_id").to_string();
    let res2 = confirm_and_apply(
        &config,
        ConfirmApplyInput {
            plan_id: pid2.clone(),
            dry_run: false,
            ..Default::default()
        },
    )
    .await
    .expect("batch upload applies");
    assert_eq!(res2["status"], "APPLIED");

    let _ = fs::remove_file(&jpg_path);
    let _ = fs::remove_file(&png_path);

    // 3. Batch link to campaigns
    let p3 = link_assets_to_campaign(
        &config,
        "1234567890",
        &[
            CampaignAssetLinkInput {
                campaign_id: "24250704150".to_string(),
                asset_id: "9001".to_string(),
                field_type: "AD_IMAGE".to_string(),
            },
            CampaignAssetLinkInput {
                campaign_id: "24250704150".to_string(),
                asset_id: "9002".to_string(),
                field_type: "AD_IMAGE".to_string(),
            },
        ],
    )
    .expect("batch campaign link preview");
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
    .expect("batch campaign link applies");
    assert_eq!(res3["status"], "APPLIED");

    // 4. Batch link to ad groups
    let p4 = link_assets_to_ad_group(
        &config,
        "1234567890",
        &[
            AdGroupAssetLinkInput {
                ad_group_id: "199897746883".to_string(),
                asset_id: "9001".to_string(),
                field_type: "AD_IMAGE".to_string(),
            },
            AdGroupAssetLinkInput {
                ad_group_id: "199897746884".to_string(),
                asset_id: "9002".to_string(),
                field_type: "AD_IMAGE".to_string(),
            },
        ],
    )
    .expect("batch ad group link preview");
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
    .expect("batch ad group link applies");
    assert_eq!(res4["status"], "APPLIED");

    // Verify all 4 HTTP payloads sent to googleAds:mutate
    let requests = mock.received_requests().await.expect("requests recorded");
    assert_eq!(requests.len(), 4);

    // Base64 of [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10] == "/9j/4AAQ"
    // Base64 of [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00] == "iVBORw0KGgoA"
    let b0: serde_json::Value = requests[0].body_json().expect("json");
    assert_eq!(b0["mutateOperations"].as_array().expect("arr").len(), 1);
    assert_eq!(
        b0["mutateOperations"][0]["assetOperation"]["create"]["imageAsset"]["data"],
        "/9j/4AAQ"
    );

    let b1: serde_json::Value = requests[1].body_json().expect("json");
    assert_eq!(b1["mutateOperations"].as_array().expect("arr").len(), 2);
    assert_eq!(
        b1["mutateOperations"][0]["assetOperation"]["create"]["name"],
        "Batch_01_JPG"
    );
    assert_eq!(
        b1["mutateOperations"][0]["assetOperation"]["create"]["imageAsset"]["data"],
        "/9j/4AAQ"
    );
    assert_eq!(
        b1["mutateOperations"][1]["assetOperation"]["create"]["name"],
        "Batch_02_PNG"
    );
    assert_eq!(
        b1["mutateOperations"][1]["assetOperation"]["create"]["imageAsset"]["data"],
        "iVBORw0KGgoA"
    );

    let b2: serde_json::Value = requests[2].body_json().expect("json");
    assert_eq!(b2["mutateOperations"].as_array().expect("arr").len(), 2);
    assert_eq!(
        b2["mutateOperations"][1]["campaignAssetOperation"]["create"]["asset"],
        "customers/1234567890/assets/9002"
    );

    let b3: serde_json::Value = requests[3].body_json().expect("json");
    assert_eq!(b3["mutateOperations"].as_array().expect("arr").len(), 2);
    assert_eq!(
        b3["mutateOperations"][1]["adGroupAssetOperation"]["create"]["adGroup"],
        "customers/1234567890/adGroups/199897746884"
    );

    std::env::remove_var("GOOGLE_ADS_API_BASE_URL");
    remove_plan(&pid1);
    remove_plan(&pid2);
    remove_plan(&pid3);
    remove_plan(&pid4);
}
