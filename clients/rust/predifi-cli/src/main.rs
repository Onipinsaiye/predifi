use clap::{Parser, Subcommand, ValueEnum};
use predifi_client::{PoolQuery, PredifiClient};
use serde_json::Value;
use std::{error::Error, fmt::Write as _};

const LOCAL_API_URL: &str = "http://localhost:3000";
const TESTNET_API_URL: &str = "https://api.predifi.com";

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Network {
    Local,
    Testnet,
}

impl Network {
    fn api_url(self) -> &'static str {
        match self {
            Self::Local => LOCAL_API_URL,
            Self::Testnet => TESTNET_API_URL,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, ValueEnum)]
enum OutputFormat {
    #[default]
    Table,
    Json,
}

#[derive(Debug, Parser)]
#[command(name = "predifi", about = "Read-only PrediFi market explorer")]
struct Cli {
    /// Network profile to query. Required to prevent accidental network ambiguity.
    #[arg(long, global = true)]
    network: Network,

    /// Output format.
    #[arg(long, global = true, value_enum, default_value = "table")]
    format: OutputFormat,

    /// Override the API base URL for the selected network.
    #[arg(long, global = true)]
    api_url: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List markets.
    List {
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        category: Option<String>,
        #[arg(long)]
        sort_by: Option<String>,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        limit: Option<u32>,
        #[arg(long)]
        offset: Option<u32>,
    },
    /// Show a market and its outcome odds.
    Show {
        #[arg(value_parser = positive_market_id)]
        market_id: i64,
    },
    /// Show one page of market prediction history.
    History {
        #[arg(value_parser = positive_market_id)]
        market_id: i64,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=100))]
        limit: u32,
        #[arg(long)]
        after: Option<String>,
    },
    /// Request a read-only market quote.
    Quote {
        #[arg(value_parser = positive_market_id)]
        market_id: i64,
        #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
        amount: i64,
        #[arg(long, default_value_t = 0)]
        outcome: u32,
    },
}

fn positive_market_id(raw: &str) -> Result<i64, String> {
    match raw.parse::<i64>() {
        Ok(id) if id > 0 => Ok(id),
        _ => Err("market ID must be a positive integer".to_owned()),
    }
}

async fn execute(cli: Cli) -> Result<Value, Box<dyn Error + Send + Sync>> {
    let base_url = cli.api_url.as_deref().unwrap_or(cli.network.api_url());
    let client = PredifiClient::new(base_url)?;
    let response = match cli.command {
        Command::List {
            status,
            category,
            sort_by,
            limit,
            offset,
        } => {
            let query = PoolQuery {
                status,
                category,
                sort_by,
                limit,
                offset,
                ..PoolQuery::default()
            };
            serde_json::to_value(client.list_pools(&query).await?)?
        }
        Command::Show { market_id } => serde_json::to_value(client.get_pool(market_id).await?)?,
        Command::History {
            market_id,
            limit,
            after,
        } => serde_json::to_value(
            client
                .market_predictions_page(market_id, after.as_deref(), Some(limit))
                .await?,
        )?,
        Command::Quote {
            market_id,
            amount,
            outcome,
        } => serde_json::to_value(client.pool_quote(market_id, amount, outcome).await?)?,
    };
    Ok(response)
}

fn render_table(value: &Value) -> String {
    let mut output = String::new();
    if let Some(markets) = value.get("pools").and_then(Value::as_array) {
        writeln!(output, "ID | NAME | STATE | STAKE | END").unwrap();
        for market in markets {
            writeln!(
                output,
                "{} | {} | {} | {} | {}",
                cell(market, "pool_id"),
                cell(market, "name"),
                cell(market, "state"),
                cell(market, "total_stake"),
                cell(market, "end_time")
            )
            .unwrap();
        }
        if markets.is_empty() {
            output.push_str("(no markets)\n");
        }
    } else if let Some(odds) = value.get("odds").and_then(Value::as_array) {
        writeln!(
            output,
            "Market {}: {} ({})",
            cell(value, "pool_id"),
            cell(value, "name"),
            cell(value, "state")
        )
        .unwrap();
        output.push_str("OUTCOME | STAKE | ODDS\n");
        for outcome in odds {
            writeln!(
                output,
                "{} | {} | {}",
                cell(outcome, "outcome"),
                cell(outcome, "stake"),
                cell(outcome, "odds")
            )
            .unwrap();
        }
    } else if let Some(predictions) = value.get("predictions").and_then(Value::as_array) {
        writeln!(output, "Market {} history", cell(value, "market_id")).unwrap();
        output.push_str("ID | USER | OUTCOME | AMOUNT | CREATED\n");
        for prediction in predictions {
            writeln!(
                output,
                "{} | {} | {} | {} | {}",
                cell(prediction, "id"),
                cell(prediction, "user_address"),
                cell(prediction, "outcome"),
                cell(prediction, "amount"),
                cell(prediction, "created_at")
            )
            .unwrap();
        }
        if predictions.is_empty() {
            output.push_str("(no history)\n");
        }
        if let Some(cursor) = value.get("next_cursor").and_then(Value::as_str) {
            writeln!(output, "Next cursor: {cursor}").unwrap();
        }
    } else {
        writeln!(
            output,
            "Market {} quote: {} units -> {} shares (fee {}, impact {} bps)",
            cell(value, "pool_id"),
            cell(value, "input_units"),
            cell(value, "output_estimate"),
            cell(value, "fee"),
            cell(value, "price_impact_bps")
        )
        .unwrap();
    }
    output
}

fn cell(value: &Value, key: &str) -> String {
    value
        .get(key)
        .map(|value| match value {
            Value::String(text) => text.clone(),
            _ => value.to_string(),
        })
        .unwrap_or_else(|| "-".to_owned())
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let format = cli.format;
    match execute(cli).await {
        Ok(value) => {
            match format {
                OutputFormat::Json => match serde_json::to_string_pretty(&value) {
                    Ok(json) => println!("{json}"),
                    Err(error) => {
                        eprintln!("predifi: failed to format JSON output: {error}");
                        std::process::exit(1);
                    }
                },
                OutputFormat::Table => print!("{}", render_table(&value)),
            }
        }
        Err(error) => {
            eprintln!("predifi: {error}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{Path, Query},
        http::StatusCode,
        routing::get,
        Json, Router,
    };
    use std::{collections::HashMap, net::SocketAddr};
    use tokio::net::TcpListener;

    async fn pool_list() -> Json<Value> {
        Json(serde_json::json!({
            "pools": [{
                "pool_id": 7,
                "name": "Market",
                "category": "Crypto",
                "total_stake": 120,
                "end_time": "2026-01-02T03:04:05Z",
                "created_at": "2026-01-01T03:04:05Z",
                "state": "active",
                "creator": "GCREATOR",
                "result": null,
                "tags": []
            }],
            "total": 1,
            "limit": 20,
            "offset": 0,
            "status": "active",
            "category": null,
            "sort_by": "new"
        }))
    }

    async fn pool_detail(Path(id): Path<i64>) -> Result<Json<Value>, StatusCode> {
        if id != 7 {
            return Err(StatusCode::NOT_FOUND);
        }
        Ok(Json(serde_json::json!({
            "pool_id": 7,
            "name": "Market",
            "category": "Crypto",
            "total_stake": 120,
            "end_time": "2026-01-02T03:04:05Z",
            "created_at": "2026-01-01T03:04:05Z",
            "state": "active",
            "creator": "GCREATOR",
            "result": null,
            "tags": [],
            "odds": [{"outcome": 0, "outcome_id": null, "stake": 120, "odds": 1.0}]
        })))
    }

    async fn history(
        Path(id): Path<i64>,
        Query(_query): Query<HashMap<String, String>>,
    ) -> Json<Value> {
        Json(serde_json::json!({
            "market_id": id,
            "predictions": [{
                "id": 1,
                "pool_id": id,
                "user_address": "GUSER",
                "outcome": 0,
                "outcome_id": null,
                "amount": 100,
                "created_at": "2026-01-01T00:00:00Z"
            }],
            "limit": 20,
            "next_cursor": null,
            "total": 1
        }))
    }

    async fn quote(
        Path(id): Path<i64>,
        Query(query): Query<HashMap<String, String>>,
    ) -> Result<Json<Value>, StatusCode> {
        if query.get("amount").map(String::as_str) != Some("100") {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(Json(serde_json::json!({
            "pool_id": id,
            "outcome": query.get("outcome").and_then(|value| value.parse::<u32>().ok()).unwrap_or(0),
            "outcome_id": format!("outcome:{id}:0"),
            "input_units": 100,
            "output_estimate": 95,
            "price_impact_bps": 50,
            "fee": 1,
            "quote_timestamp": 1_767_225_600
        })))
    }

    async fn mock_server() -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route("/api/v1/pools", get(pool_list))
            .route("/api/v1/pools/:id", get(pool_detail))
            .route("/api/v1/pools/:id/quote", get(quote))
            .route("/api/v1/markets/:id/predictions", get(history));
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}"), task)
    }

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).unwrap()
    }

    #[tokio::test]
    async fn commands_read_mocked_market_endpoints() {
        let (api_url, server) = mock_server().await;
        let list = execute(parse(&[
            "predifi", "--network", "local", "--api-url", &api_url, "list",
        ]))
        .await
        .unwrap();
        assert_eq!(list["pools"][0]["pool_id"], 7);

        let show = execute(parse(&[
            "predifi", "--network", "local", "--api-url", &api_url, "show", "7",
        ]))
        .await
        .unwrap();
        assert_eq!(show["odds"][0]["outcome"], 0);

        let history = execute(parse(&[
            "predifi", "--network", "local", "--api-url", &api_url, "history", "7",
        ]))
        .await
        .unwrap();
        assert_eq!(history["predictions"][0]["amount"], 100);

        let quote = execute(parse(&[
            "predifi", "--network", "local", "--api-url", &api_url, "quote", "7", "--amount",
            "100",
        ]))
        .await
        .unwrap();
        assert_eq!(quote["output_estimate"], 95);
        server.abort();
    }

    #[test]
    fn rejects_missing_network_and_malformed_market_ids() {
        assert!(Cli::try_parse_from(["predifi", "list"]).is_err());
        assert!(Cli::try_parse_from(["predifi", "--network", "local", "show", "nope"]).is_err());
        assert!(Cli::try_parse_from(["predifi", "--network", "local", "show", "0"]).is_err());
        assert!(Cli::try_parse_from([
            "predifi", "--network", "local", "quote", "7", "--amount", "0"
        ])
        .is_err());
    }

    #[tokio::test]
    async fn unknown_market_is_reported_as_not_found() {
        let (api_url, server) = mock_server().await;
        let cli = parse(&[
            "predifi",
            "--network",
            "local",
            "--api-url",
            &api_url,
            "show",
            "8",
        ]);
        let error = execute(cli).await.unwrap_err();
        assert!(error.to_string().contains("not found"));
        server.abort();
    }

    #[test]
    fn table_output_has_stable_headers_and_rows() {
        let table = render_table(&serde_json::json!({
            "pools": [{
                "pool_id": 7,
                "name": "Market",
                "state": "active",
                "total_stake": 120,
                "end_time": "2026-01-02T03:04:05Z"
            }]
        }));
        assert_eq!(
            table,
            "ID | NAME | STATE | STAKE | END\n7 | Market | active | 120 | 2026-01-02T03:04:05Z\n"
        );
    }
}
