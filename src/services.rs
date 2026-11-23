use super::*;

pub(crate) fn repo_root() -> Result<PathBuf> {
    Ok(PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}

pub(crate) fn runtime_dir(repo_root: &Path) -> PathBuf {
    std::env::var_os(DATA_DIR_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root.join("bottom_up"))
}

pub(crate) async fn read_iroh_services_key(runtime_dir: &Path) -> Result<Option<String>> {
    let key_path = runtime_dir.join(IROH_SERVICES_API_KEY_FILE);
    let key = match tokio::fs::read_to_string(&key_path).await {
        Ok(key) => key.trim().to_string(),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", key_path.display())),
    };
    Ok((!key.is_empty()).then_some(key))
}

pub(crate) async fn start_iroh_services_client(
    runtime_dir: &Path,
    endpoint: &Endpoint,
    endpoint_name: &str,
) -> Result<Option<iroh_services::Client>> {
    let Some(key) = read_iroh_services_key(runtime_dir).await? else {
        return Ok(None);
    };

    println!(
        "waiting up to {}s for Iroh endpoint to report online before starting iroh-services client",
        IROH_SERVICES_ONLINE_TIMEOUT.as_secs()
    );
    if timeout(IROH_SERVICES_ONLINE_TIMEOUT, endpoint.online())
        .await
        .is_err()
    {
        eprintln!(
            "iroh-services relay not reachable after {}s - continuing without the iroh-services client",
            IROH_SERVICES_ONLINE_TIMEOUT.as_secs()
        );
        return Ok(None);
    }

    let client = iroh_services::Client::builder(endpoint)
        .api_secret_from_str(&key)?
        .name(endpoint_name)?
        .build()
        .await
        .context("starting iroh-services client")?;
    client
        .ping()
        .await
        .context("pinging iroh-services after client startup")?;
    println!("iroh-services metrics client started as {endpoint_name}");
    Ok(Some(client))
}

/// Binds this chassis's Iroh endpoint. When iroh_api_key.txt is present,
/// uses an iroh-services relay preset - the same persisted endpoint_secret
/// carried over explicitly (so this chassis's EndpointId never changes),
/// plus an authenticated relay and a ready-made telemetry client sharing
/// the preset's own api_secret. Falls back to the plain N0 preset with no
/// telemetry when the key file is absent - exactly as optional as
/// telemetry was before this, just wired in at bind time instead of
/// tacked on after via a separate start_iroh_services_client call.
/// The client and the preset it was built from - kept together since
/// setting up net-diagnostics (`setup_net_diagnostics`) needs both: the
/// client to grant the capability, the preset to know who to grant it to
/// (`preset.api_secret().addr().id`).
pub(crate) type IrohServicesHandle = (iroh_services::Client, iroh_services::IrohServicesPreset);

pub(crate) async fn bind_endpoint_with_services(
    runtime_dir: &Path,
    endpoint_secret: SecretKey,
    endpoint_name: &str,
) -> Result<(Endpoint, Option<IrohServicesHandle>)> {
    let Some(key) = read_iroh_services_key(runtime_dir).await? else {
        let endpoint = Endpoint::builder(presets::N0)
            .secret_key(endpoint_secret)
            .bind()
            .await
            .context("binding Iroh endpoint")?;
        return Ok((endpoint, None));
    };

    let preset = iroh_services::preset()
        .secret_key(endpoint_secret)
        .relays([IROH_SERVICES_RELAY_URL])?
        .api_secret_from_str(&key)?
        .build()?;
    let endpoint = Endpoint::bind(preset.clone())
        .await
        .context("binding Iroh endpoint with iroh-services preset")?;

    println!(
        "waiting up to {}s for Iroh endpoint to report online before starting iroh-services client",
        IROH_SERVICES_ONLINE_TIMEOUT.as_secs()
    );
    if timeout(IROH_SERVICES_ONLINE_TIMEOUT, endpoint.online())
        .await
        .is_err()
    {
        // Unbounded before 2026-10-26: with the relay unreachable, startup
        // never got as far as binding the HTTP port. Keep the same endpoint
        // (and its authenticated relay, which the fleet's peers home on -
        // falling back to N0 here would leave them unreachable) and let the
        // client come up whenever the relay does.
        eprintln!(
            "iroh-services relay not reachable after {}s - continuing startup; the iroh-services client will start in the background once it is",
            IROH_SERVICES_ONLINE_TIMEOUT.as_secs()
        );
        let background_endpoint = endpoint.clone();
        let endpoint_name = endpoint_name.to_string();
        tokio::spawn(async move {
            background_endpoint.online().await;
            let services =
                match start_services_preset_client(preset, &background_endpoint, &endpoint_name)
                    .await
                {
                    Ok(services) => services,
                    Err(error) => {
                        eprintln!("background iroh-services client startup failed: {error:?}");
                        return;
                    }
                };
            if let Err(error) = setup_net_diagnostics(Some(&services)).await {
                eprintln!("setting up iroh-services net diagnostics failed: {error:?}");
            }
            // Hold the client for the life of the process, as the
            // foreground path's caller does.
            let _services = services;
            std::future::pending::<()>().await;
        });
        return Ok((endpoint, None));
    }
    let services = start_services_preset_client(preset, &endpoint, endpoint_name).await?;
    Ok((endpoint, Some(services)))
}

pub(crate) async fn start_services_preset_client(
    preset: iroh_services::IrohServicesPreset,
    endpoint: &Endpoint,
    endpoint_name: &str,
) -> Result<IrohServicesHandle> {
    let client = preset
        .client_builder(endpoint)
        .name(endpoint_name)?
        .build()
        .await
        .context("starting iroh-services client")?;
    client
        .ping()
        .await
        .context("pinging iroh-services after client startup")?;
    println!("iroh-services metrics client started as {endpoint_name}");
    Ok((client, preset))
}

/// Grants iroh-services' own platform endpoint (derived from the API
/// secret's own address) permission to request a network diagnostics
/// report from this endpoint on demand, and registers the ClientHost
/// protocol handler so the platform can actually dial back in to ask for
/// one. Reuses the already-built telemetry client rather than starting a
/// second one - a no-op (returns Ok(()) immediately) when telemetry isn't
/// configured for this chassis, matching every other iroh-services piece's
/// optionality.
pub(crate) async fn setup_net_diagnostics(services: Option<&IrohServicesHandle>) -> Result<()> {
    let Some((client, preset)) = services else {
        return Ok(());
    };
    let remote_id = preset.api_secret().addr().id;
    let client = client.clone();
    tokio::spawn(async move {
        match client
            .grant_capability(remote_id, vec![iroh_services::caps::NetDiagnosticsCap::GetAny])
            .await
        {
            Ok(()) => println!("granted net-diagnostics capability to iroh-services ({remote_id})"),
            Err(error) => {
                eprintln!("failed to grant net-diagnostics capability to iroh-services: {error:?}")
            }
        }
    });
    Ok(())
}
