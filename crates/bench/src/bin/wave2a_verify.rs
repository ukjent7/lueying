use lueying_rerank::lm::SentenceModel;
use std::path::Path;

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        return Err(
            "usage: wave2a_verify <packed.safetensors> <deq-f32.safetensors> <out.json>".into(),
        );
    }
    let packed_bytes = std::fs::read(&args[1]).map_err(|e| format!("{}: {e}", args[1]))?;
    let deq_bytes = std::fs::read(&args[2]).map_err(|e| format!("{}: {e}", args[2]))?;
    let packed = SentenceModel::load(&packed_bytes).map_err(|e| format!("packed: {e}"))?;
    let deq = SentenceModel::load(&deq_bytes).map_err(|e| format!("deq: {e}"))?;
    let words = [
        "北京",
        "天气",
        "我们",
        "输入法",
        "北京大学",
        "今天天气很好",
        "这是一个测试",
        "中华人民共和国",
        "你好",
        "世界",
        "开发",
        "模型",
        "量化",
        "候选",
        "中文输入",
        "用户体验",
        "深度学习",
        "神经网络",
        " zero ",
        "",
    ];
    let mut worst = 0.0f32;
    let mut rows = Vec::new();
    for context in ["", "我想去", "今天的", "他说这个问题"] {
        let a = packed.score(context, &words);
        let b = deq.score(context, &words);
        if a.len() != b.len() {
            return Err("score length mismatch".into());
        }
        let error = a
            .iter()
            .zip(&b)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0, f32::max);
        worst = worst.max(error);
        rows.push(
            serde_json::json!({"context": context, "scores": a.len(), "max_abs_error": error}),
        );
    }
    let result = serde_json::json!({
        "packed": args[1],
        "dequantized": args[2],
        "max_abs_error": worst,
        "pass": worst < 1e-5,
        "contexts": rows,
    });
    if let Some(parent) = Path::new(&args[3]).parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(
        &args[3],
        serde_json::to_vec_pretty(&result).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    println!(
        "{}",
        serde_json::to_string(&result).map_err(|e| e.to_string())?
    );
    if worst < 1e-5 {
        Ok(())
    } else {
        Err(format!("max error {worst}"))
    }
}
