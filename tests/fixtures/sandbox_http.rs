use axum::{Router, http::Uri};
use std::path::Path;
use tokio::{net::UnixListener, task::JoinHandle};

pub fn serve(socket: &Path, router: Router) -> JoinHandle<()> {
    let listener = UnixListener::bind(socket).unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() })
}

pub fn transfer_path(uri: &Uri) -> String {
    reqwest::Url::parse(&format!("http://localhost{uri}"))
        .unwrap()
        .query_pairs()
        .find(|(name, _)| name == "path")
        .unwrap()
        .1
        .into_owned()
}
