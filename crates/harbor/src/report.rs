//! `harbor bots`: run the seeded bot market and write `report.json` for the dashboard.
use harbor_bots::{pnl_by_kind, simulate, BotConfig, Kind, MARKET};
use serde_json::json;
use std::path::Path;

pub fn run(dir: &Path, cfg: &BotConfig) -> Result<String, String> {
    let r = simulate(cfg);
    let e18 = 1_000_000_000_000_000_000f64;
    // price in hUSD per token for display: tick * tick_size / lot_size
    let px = |tick: u32| tick as f64 * MARKET.tick_size as f64 / MARKET.lot_size as f64;
    let fills: Vec<_> = r
        .fills
        .iter()
        .rev()
        .take(300)
        .map(|f| {
            json!({
                "block": f.block, "price": px(f.trade.tick), "lots": f.trade.lots,
                "side": if f.trade.taker_is_buy { "buy" } else { "sell" },
                "maker": f.trade.maker, "taker": f.trade.taker,
            })
        })
        .collect();
    let report = json!({
        "seed": cfg.seed,
        "blocks": cfg.blocks,
        "trade_log_hash": format!("0x{}", hex::encode(r.trade_log_hash)),
        "trades": r.fills.len(),
        "rejected_orders": r.rejected_orders,
        "fees_hUSD": r.fees_quote as f64 / e18,
        "series": r.series.iter().map(|(b, fair, last, bb, ba)| json!([b, px(*fair), if *last == 0 { serde_json::Value::Null } else { json!(px(*last)) }, if *bb == 0 { serde_json::Value::Null } else { json!(px(*bb)) }, if *ba == 0 { serde_json::Value::Null } else { json!(px(*ba)) }])).collect::<Vec<_>>(),
        "pnl_by_kind": pnl_by_kind(&r).iter().map(|(k, pnl, trades)| json!({"kind": k.name(), "pnl_hUSD": *pnl as f64 / e18, "fills": trades})).collect::<Vec<_>>(),
        "bots": r.stats.iter().enumerate().map(|(i, s)| json!({"id": i, "kind": s.kind.name(), "fills": s.trades, "pnl_hUSD": s.pnl as f64 / e18})).collect::<Vec<_>>(),
        "book": { "bids": r.final_book.0.iter().rev().take(12).map(|(t, l)| json!([px(*t), l])).collect::<Vec<_>>(),
                  "asks": r.final_book.1.iter().take(12).map(|(t, l)| json!([px(*t), l])).collect::<Vec<_>>() },
        "recent_fills": fills,
    });
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let path = dir.join("report.json");
    std::fs::write(&path, serde_json::to_string(&report).unwrap()).map_err(|e| e.to_string())?;
    let _ = Kind::Noise;
    Ok(format!("{} blocks, {} trades, trade-log hash 0x{}; wrote {}", cfg.blocks, r.fills.len(), hex::encode(r.trade_log_hash), path.display()))
}
