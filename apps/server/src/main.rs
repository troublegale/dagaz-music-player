use dagaz_server::{
    Config, create_s3, maintenance, new_pairing_code, open_database, open_state, router, run_jobs,
};
use std::net::SocketAddr;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let config = Config::from_env()?;
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => {}
        ["pair-code"] => {
            let _publication = maintenance::pairing_lock(&config)?;
            let db = open_database(&config).await?;
            println!("{}", new_pairing_code(&db).await?);
            db.close().await;
            return Ok(());
        }
        ["doctor"] => {
            println!(
                "{}",
                serde_json::to_string_pretty(&maintenance::doctor(&config).await?)?
            );
            return Ok(());
        }
        ["backup", "--output", output] => {
            maintenance::backup(&config, std::path::Path::new(output)).await?;
            return Ok(());
        }
        ["restore", "--input", input] => {
            maintenance::restore(&config, std::path::Path::new(input)).await?;
            return Ok(());
        }
        _ => {
            return Err(
                "usage: dagaz [pair-code | doctor | backup --output PATH | restore --input PATH]"
                    .into(),
            );
        }
    }
    let _instance = maintenance::server_lock(&config)?;
    maintenance::require_ready(&config)?;
    let db = open_database(&config).await?;
    let s3 = create_s3(&config)?;
    let listen = config.listen;
    let state = open_state(config, db.clone(), s3).await?;
    let app = router(state.clone());
    let listener = tokio::net::TcpListener::bind(listen).await?;
    eprintln!("Dagaz listening on {}", listener.local_addr()?);
    let (stop_send, mut stop) = tokio::sync::watch::channel(false);
    let mut worker = tokio::spawn(run_jobs(state.clone(), stop.clone()));
    let mut cleanup_stop = stop.clone();
    let cleanup_state = state.clone();
    let cleanup = tokio::spawn(async move {
        let mut timer = tokio::time::interval(std::time::Duration::from_secs(900));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cleanup_stop.changed() => break,
                _ = timer.tick() => {}
            }
            if let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
                let result = tokio::select! {
                    _ = cleanup_stop.changed() => break,
                    result = maintenance::collect(&cleanup_state, now.as_secs() as i64) => result,
                };
                if let Err(error) = result {
                    eprintln!("Maintenance pass incomplete: {error}");
                }
            }
        }
    });
    let http_stop = stop_send.clone();
    let mut server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            tokio::select! {_=shutdown_signal()=>{let _=http_stop.send(true);},_=stop.changed()=>{}}
            state.close_event_streams();
        })
        .await
    });
    tokio::select! {
        result=&mut server=>{let _=stop_send.send(true);result??;worker.await??;},
        result=&mut worker=>{let _=stop_send.send(true);server.await??;result??;},
    }
    cleanup.await?;
    db.close().await;
    Ok(())
}

async fn shutdown_signal() {
    let interrupt = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! { _ = interrupt => {}, _ = terminate => {} }
}
