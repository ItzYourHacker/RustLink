use serde_json::json;

use crate::web::{self, Request, Response};

pub async fn handle(request: &Request) -> Response {
    if request.method == "GET" {
        return web::json(request, 200, &json!([])).await;
    }
    web::error(request, 409, "Conflict", "Cluster workers are not enabled.", false).await
}
