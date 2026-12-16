//! 离线把 `conditional.bin`(`LYCM v1`)编译成 `conditional.lyci`(稀疏回退自动机)。
//!
//! 只读 v1 资产:不改写、不重训、不改动任何定点分值。产物先写同目录临时文件,
//! 全部校验通过后再原子替换;失败时盘上的旧索引保持原样。
//!
//! ```text
//! cargo run -p lueying-dict --release --example build_conditional_index
//! cargo run -p lueying-dict --release --example build_conditional_index -- <conditional.bin> [out.lyci]
//! ```

use lueying_dict::conditional::{ConditionalModel, automaton::CharAutomaton, index};
use std::path::PathBuf;

fn main() -> std::io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let source = PathBuf::from(
        args.next()
            .unwrap_or_else(|| "../../data/conditional.bin".into()),
    );
    let out = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| source.with_extension("lyci"));
    // 构建只读 v1 的字符表;同目录若已有旧索引,模型顺手映射了也不影响重建。
    let model = ConditionalModel::open(&source)?;
    println!("source {} revision {:x}", source.display(), model.revision);
    let (bytes, report) = index::build(&model)?;
    println!("{report}");
    index::write_atomic(&out, &bytes)?;
    // 从盘上重新映射一遍,确认落盘内容与内存里验过的一致。
    let automaton = CharAutomaton::open(&out, model.revision, source.metadata()?.len())?;
    assert_eq!(automaton.state_count(), report.states);
    assert_eq!(automaton.edge_count(), report.edges);
    println!(
        "wrote {} ({} bytes mapped)",
        out.display(),
        automaton.mapped_bytes()
    );
    Ok(())
}
