pub mod github;
pub mod linear;
pub mod sandbox;

use axum::Router;
use tokio::{net::TcpListener, task::JoinHandle};

pub struct Server(pub String, pub JoinHandle<()>);

impl Server {
    pub async fn start(router: Router) -> Self {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        Self(
            url,
            tokio::spawn(async move {
                axum::serve(socket, router).await.unwrap();
            }),
        )
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.1.abort();
    }
}

fn json_response(value: serde_json::Value) -> axum::response::Response {
    use axum::response::IntoResponse;
    ([("content-type", "application/json")], value.to_string()).into_response()
}
