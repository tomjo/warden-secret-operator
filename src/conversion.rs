use axum::extract::DefaultBodyLimit;
use axum::routing::post;
use axum::{Json, Router};
use k8s_openapi::jiff::Timestamp;
use kube::core::conversion::{ConversionRequest, ConversionResponse, ConversionReview};
use kube::core::response::Status;
use serde_json::{json, Value};

/// Routes of the web server: only the CRD conversion webhook.
pub fn router() -> Router {
    Router::new()
        .route("/crdconvert", post(crdconvert_handler))
        // The API server sends all objects of a list in one request, which can exceed axum's 2 MB default.
        .layer(DefaultBodyLimit::disable())
}

async fn crdconvert_handler(Json(body): Json<ConversionReview>) -> Json<ConversionReview> {
    let req: ConversionRequest = match body.try_into() {
        Ok(req) => req,
        Err(err) => {
            error!("Invalid CRD conversion request: {}", err);
            return Json(
                ConversionResponse::invalid(Status::failure(
                    &err.to_string(),
                    "ConversionRequestInvalid",
                ))
                .into_review(),
            );
        }
    };
    Json(convert_all(req).await.into_review())
}

async fn convert_all(req: ConversionRequest) -> ConversionResponse {
    let desired_api_version = &req.desired_api_version.clone();
    let mut converted_objects: Vec<Value> = Vec::new();
    let objects_to_convert = req.objects.clone();
    let res = ConversionResponse::from(req);

    for obj in objects_to_convert {
        let converted_object = match convert(obj, desired_api_version) {
            Ok(converted_value) => converted_value,
            Err(err) => {
                return res.failure(Status::failure(err.message.as_ref(), "ConversionFailure"));
            }
        };
        converted_objects.push(converted_object);
    }
    res.success(converted_objects)
}

fn convert(mut request_obj: Value, desired_api_version: &str) -> Result<Value, Status> {
    let current_api_version: String = request_obj
        .as_object()
        .map(|x| x.get("apiVersion"))
        .flatten()
        .map(|x| x.as_str())
        .flatten()
        .ok_or(Status::failure(
            "No apiVersion in request",
            "ConversionRequestInvalid",
        ))?
        .to_string();

    if current_api_version == desired_api_version {
        return Err(Status::failure(
            format!("Already at desired API version {}", desired_api_version).as_ref(),
            "AlreadyAtDesiredAPIVersion",
        ));
    }
    match desired_api_version {
        "tomjo.net/v1" => match current_api_version.as_str() {
            "tomjo.net/v2" => {
                request_obj["apiVersion"] = Value::String("tomjo.net/v1".to_string());
                request_obj["status"]["start_time"] = request_obj["status"]["startTime"].clone();
                request_obj["status"]["phase"] = Value::String("Succeeded".to_string());
                request_obj["status"]
                    .as_object_mut()
                    .and_then(|m| m.remove("observedGeneration"));
                request_obj["status"]
                    .as_object_mut()
                    .and_then(|m| m.remove("startTime"));

                if let Some(conditions) = request_obj["status"]["conditions"].as_array_mut() {
                    for condition in conditions {
                        if let Some(condition_type) = condition["type"].as_str() {
                            if condition_type == "Ready" {
                                condition["status"] = conv_status_to_bool(&condition["status"]);
                                break;
                            }
                        }
                    }
                }
                trace_conversion(
                    &request_obj,
                    current_api_version.as_str(),
                    desired_api_version,
                );
                Ok(request_obj)
            }
            _ => Err(Status::failure(
                format!(
                    "Unsupported API conversion from {} to {}",
                    current_api_version, desired_api_version
                )
                .as_ref(),
                "UnsupportedAPIConversion",
            )),
        },
        "tomjo.net/v2" => match current_api_version.as_str() {
            "tomjo.net/v1" => {
                request_obj["apiVersion"] = Value::String("tomjo.net/v2".to_string());
                let orig_start_time = request_obj["status"]["start_time"].clone();
                request_obj["status"]["startTime"] = if orig_start_time.is_null() {
                    Value::Null
                } else {
                    Value::String(Timestamp::now().to_string())
                };
                request_obj["status"]
                    .as_object_mut()
                    .and_then(|m| m.remove("phase"));
                request_obj["status"]
                    .as_object_mut()
                    .and_then(|m| m.remove("start_time"));
                request_obj["status"]["observedGeneration"] = json!(0);

                if let Some(conditions) = request_obj["status"]["conditions"].as_array_mut() {
                    for condition in conditions {
                        if let Some(condition_type) = condition["type"].as_str() {
                            if condition_type == "Ready" {
                                condition["status"] = conv_status_to_str(&condition["status"]);
                                break;
                            }
                        }
                    }
                }
                trace_conversion(
                    &request_obj,
                    current_api_version.as_str(),
                    desired_api_version,
                );
                Ok(request_obj)
            }
            _ => Err(Status::failure(
                format!(
                    "Unsupported API conversion from {} to {}",
                    current_api_version, desired_api_version
                )
                .as_ref(),
                "UnsupportedAPIConversion",
            )),
        },
        _ => Err(Status::failure(
            format!("Unsupported API version {}", desired_api_version).as_ref(),
            "UnsupportedAPIVersion",
        )),
    }
}

fn trace_conversion(object: &Value, from: &str, to: &str) {
    let metadata = &object["metadata"];
    trace!(
        "Converting WardenSecret {}/{} from {} to {}",
        metadata["namespace"].as_str().unwrap_or_default(),
        metadata["name"].as_str().unwrap_or_default(),
        from,
        to
    );
}

fn conv_status_to_bool(status: &Value) -> Value {
    return if status.as_str() == Some("True") {
        Value::Bool(true)
    } else if status.as_str() == Some("False") {
        Value::Bool(false)
    } else {
        Value::Bool(true)
    };
}

fn conv_status_to_str(status: &Value) -> Value {
    return if status.as_bool() == Some(true) {
        Value::String("True".to_string())
    } else if status.as_bool() == Some(false) {
        Value::String("False".to_string())
    } else {
        Value::String("Unknown".to_string())
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::{header, Request, StatusCode};
    use tower::ServiceExt;

    async fn send(method: &str, path: &str, body: String) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        let response = router().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn review(desired: &str, objects: Vec<Value>) -> String {
        json!({
            "apiVersion": "apiextensions.k8s.io/v1",
            "kind": "ConversionReview",
            "request": {"uid": "u1", "desiredAPIVersion": desired, "objects": objects},
        })
        .to_string()
    }

    fn v2_object(name: &str) -> Value {
        json!({
            "apiVersion": "tomjo.net/v2",
            "kind": "WardenSecret",
            "metadata": {"name": name},
            "spec": {"type": "Opaque", "item": "apps/db"},
            "status": {
                "startTime": "2024-01-01T00:00:00Z",
                "observedGeneration": 1,
                "conditions": [{"type": "Ready", "status": "True"}],
            },
        })
    }

    #[tokio::test]
    async fn converts_v2_to_v1() {
        let (status, body) = send(
            "POST",
            "/crdconvert",
            review("tomjo.net/v1", vec![v2_object("a")]),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["response"]["uid"], "u1");
        assert_eq!(body["response"]["result"]["status"], "Success");
        let object = &body["response"]["convertedObjects"][0];
        assert_eq!(object["apiVersion"], "tomjo.net/v1");
        assert_eq!(object["spec"]["item"], "apps/db");
        assert_eq!(object["status"]["start_time"], "2024-01-01T00:00:00Z");
        assert_eq!(object["status"]["conditions"][0]["status"], true);
    }

    #[tokio::test]
    async fn converts_v1_to_v2() {
        let object = json!({
            "apiVersion": "tomjo.net/v1",
            "kind": "WardenSecret",
            "metadata": {"name": "a"},
            "spec": {"type": "Opaque", "item": "/db"},
            "status": {
                "start_time": "2024-01-01T00:00:00Z",
                "phase": "Succeeded",
                "conditions": [{"type": "Ready", "status": false}],
            },
        });
        let (status, body) =
            send("POST", "/crdconvert", review("tomjo.net/v2", vec![object])).await;
        assert_eq!(status, StatusCode::OK);
        let object = &body["response"]["convertedObjects"][0];
        assert_eq!(object["apiVersion"], "tomjo.net/v2");
        assert_eq!(object["status"]["conditions"][0]["status"], "False");
        assert_eq!(object["status"]["observedGeneration"], 0);
    }

    #[tokio::test]
    async fn reports_unsupported_version_and_missing_request() {
        let (status, body) = send(
            "POST",
            "/crdconvert",
            review("tomjo.net/v9", vec![v2_object("a")]),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["response"]["result"]["status"], "Failure");

        let empty = json!({"apiVersion": "apiextensions.k8s.io/v1", "kind": "ConversionReview"});
        let (status, body) = send("POST", "/crdconvert", empty.to_string()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["response"]["result"]["status"], "Failure");
    }

    #[tokio::test]
    async fn accepts_requests_over_two_megabytes() {
        let name = "a".repeat(3 * 1024 * 1024);
        let (status, _) = send(
            "POST",
            "/crdconvert",
            review("tomjo.net/v1", vec![v2_object(&name)]),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn rejects_other_methods_paths_and_bodies() {
        let (status, _) = send("GET", "/crdconvert", String::new()).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        let (status, _) = send("POST", "/", String::new()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send("POST", "/crdconvert", "no json".to_owned()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}
