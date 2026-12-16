//! 跨语言置信度校准。
//!
//! 第一版只支持三种可序列化的单调变换:
//!
//! * 恒等:输入已经是一个概率,只做有限值与 `[0, 1]` 钳位;
//! * Platt:在 logit 空间做 `sigmoid(a * logit + b)`,要求 `a > 0`;
//! * 温度缩放:在 logit 空间做 `sigmoid(logit / T)`,要求 `T > 0`;
//! * 保序分段表:在基础变换之后,对 `[0, 1]` 内的概率做单调线性插值。
//!
//! 所有参数在构造与解码时都做严格校验:非有限、概率点越界、输入点不严格
//! 递增、输出点下降都会返回 [`CalibrationError`]。没有校准资产时使用
//! [`Calibrator::identity`],输出仍然严格有限并落在 `[0, 1]`。

/// 校准文本格式版本。
pub const CALIBRATION_FORMAT_VERSION: u32 = 1;

/// 文本格式首行。
const MAGIC: &str = "lueying-calibration";

/// 一个保序校准点。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CalibrationPoint {
    /// 基础变换后的输入概率。
    pub input: f32,
    /// 校准后的输出概率。
    pub output: f32,
}

impl CalibrationPoint {
    /// 新建一个校准点;合法性在加入 [`Calibrator`] 时统一校验。
    pub const fn new(input: f32, output: f32) -> Self {
        Self { input, output }
    }
}

/// 基础校准变换。
#[derive(Clone, Copy, Debug, PartialEq)]
enum BaseCalibration {
    Identity,
    Platt { a: f32, b: f32 },
    Temperature { temperature: f32 },
}

impl BaseCalibration {
    fn label(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Platt { .. } => "platt",
            Self::Temperature { .. } => "temperature",
        }
    }
}

/// 单调置信度校准器。
#[derive(Clone, Debug, PartialEq)]
pub struct Calibrator {
    format_version: u32,
    base: BaseCalibration,
    table: Vec<CalibrationPoint>,
}

impl Default for Calibrator {
    fn default() -> Self {
        Self::identity()
    }
}

impl Calibrator {
    /// 没有校准资产时的恒等回退。输入概率只做钳位与 `NaN` 保守处理。
    pub fn identity() -> Self {
        Self {
            format_version: CALIBRATION_FORMAT_VERSION,
            base: BaseCalibration::Identity,
            table: Vec::new(),
        }
    }

    /// Platt 校准 `sigmoid(a * logit(p) + b)`。
    ///
    /// `a` 必须是有限正数,`b` 必须有限;负斜率或非有限参数直接拒绝。
    pub fn platt(a: f32, b: f32) -> Result<Self, CalibrationError> {
        validate_positive("platt.a", a)?;
        validate_finite("platt.b", b)?;
        Ok(Self {
            format_version: CALIBRATION_FORMAT_VERSION,
            base: BaseCalibration::Platt { a, b },
            table: Vec::new(),
        })
    }

    /// 温度缩放 `sigmoid(logit(p) / temperature)`。
    pub fn temperature(temperature: f32) -> Result<Self, CalibrationError> {
        validate_positive("temperature", temperature)?;
        Ok(Self {
            format_version: CALIBRATION_FORMAT_VERSION,
            base: BaseCalibration::Temperature { temperature },
            table: Vec::new(),
        })
    }

    /// 只使用保序分段表。
    pub fn isotonic(
        points: impl IntoIterator<Item = CalibrationPoint>,
    ) -> Result<Self, CalibrationError> {
        Self::identity().with_isotonic(points)
    }

    /// 在现有基础变换之后追加保序分段表。
    pub fn with_isotonic(
        mut self,
        points: impl IntoIterator<Item = CalibrationPoint>,
    ) -> Result<Self, CalibrationError> {
        let table: Vec<CalibrationPoint> = points.into_iter().collect();
        validate_table(&table)?;
        self.table = table;
        Ok(self)
    }

    /// 是否没有任何实际校准(恒等且没有分段表)。
    pub fn is_identity(&self) -> bool {
        self.base == BaseCalibration::Identity && self.table.is_empty()
    }

    /// 基础变换名称。
    pub fn base_label(&self) -> &'static str {
        self.base.label()
    }

    /// 保序分段表。
    pub fn points(&self) -> &[CalibrationPoint] {
        &self.table
    }

    /// 校准一个已经处于概率空间的分数。
    ///
    /// 输出一定有限且落在 `[0, 1]`。`NaN` 回退到保守的 `0.5`;输入越界先
    /// 钳位,不产生非有限中间值。
    pub fn calibrate_probability(&self, probability: f32) -> f32 {
        let probability = sanitize_probability(probability);
        let calibrated = match self.base {
            BaseCalibration::Identity => probability,
            BaseCalibration::Platt { a, b } => sigmoid(a * logit(probability) + b),
            BaseCalibration::Temperature { temperature } => {
                sigmoid(logit(probability) / temperature)
            }
        };
        sanitize_probability(self.apply_table(calibrated))
    }

    /// 校准一个 logit 分数。
    ///
    /// 直接在 **logit 空间**做变换:恒等 `sigmoid(logit)`、Platt
    /// `sigmoid(a * logit + b)`、温度 `sigmoid(logit / T)`,最后在概率空间
    /// 套保序分段表。不会先 `sigmoid` 再 `logit` 还原——那条路径在极端概率处
    /// 会把浮点精度丢在不必要的地方。
    ///
    /// 参数接受 `f32` 或 `f64`([`Into<f64>`]):内部统一用 `f64` 计算,避免
    /// 大 `logit` 与极小温度相乘时中途溢出。输出一定有限且落在 `[0, 1]`;
    /// `NaN` 回退到保守的 `0.5`。
    pub fn calibrate_logit(&self, logit: impl Into<f64>) -> f32 {
        let mut logit = logit.into();
        if !logit.is_finite() {
            // ±inf 仍然有确定的单调极限;`NaN` 才是无信息,保守回退 0.5。
            if logit.is_nan() {
                return sanitize_probability(self.apply_table(0.5));
            }
            logit = if logit > 0.0 { f64::MAX } else { f64::MIN };
        }
        let scaled = match self.base {
            BaseCalibration::Identity => logit,
            BaseCalibration::Platt { a, b } => f64::from(a) * logit + f64::from(b),
            BaseCalibration::Temperature { temperature } => logit / f64::from(temperature),
        };
        let value = if scaled.is_nan() {
            0.5
        } else {
            sigmoid_f64(scaled)
        };
        sanitize_probability(self.apply_table(value as f32))
    }

    fn apply_table(&self, probability: f32) -> f32 {
        if self.table.is_empty() {
            return probability;
        }
        let first = self.table[0];
        let last = self.table[self.table.len() - 1];
        if probability <= first.input {
            return first.output;
        }
        if probability >= last.input {
            return last.output;
        }
        let right = self
            .table
            .partition_point(|point| point.input <= probability);
        let left = &self.table[right - 1];
        let right = &self.table[right];
        let span = right.input - left.input;
        if span <= 0.0 {
            return left.output;
        }
        let ratio = (probability - left.input) / span;
        left.output + (right.output - left.output) * ratio
    }

    /// 序列化为稳定文本格式。
    pub fn encode_text(&self) -> String {
        let mut text = format!("{MAGIC} {CALIBRATION_FORMAT_VERSION}\n");
        match self.base {
            BaseCalibration::Identity => text.push_str("base identity\n"),
            BaseCalibration::Platt { a, b } => {
                text.push_str(&format!("base platt {a} {b}\n"));
            }
            BaseCalibration::Temperature { temperature } => {
                text.push_str(&format!("base temperature {temperature}\n"));
            }
        }
        text.push_str(&format!("points {}\n", self.table.len()));
        for point in &self.table {
            text.push_str(&format!("{} {}\n", point.input, point.output));
        }
        text
    }

    /// 从稳定文本格式解码。拒绝版本不符、非有限参数、越界点与非单调表。
    pub fn decode_text(text: &str) -> Result<Self, CalibrationError> {
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();
        if lines.len() < 3 {
            return Err(CalibrationError::InvalidFormat {
                detail: "校准文本至少需要版本、基础变换与点数三行".to_string(),
            });
        }

        let mut header = lines[0].split_whitespace();
        if header.next() != Some(MAGIC) {
            return Err(CalibrationError::InvalidFormat {
                detail: "缺少校准魔数".to_string(),
            });
        }
        let version = header
            .next()
            .ok_or_else(|| CalibrationError::InvalidFormat {
                detail: "缺少格式版本".to_string(),
            })?
            .parse::<u32>()
            .map_err(|_| CalibrationError::InvalidFormat {
                detail: "格式版本不是整数".to_string(),
            })?;
        if header.next().is_some() {
            return Err(CalibrationError::InvalidFormat {
                detail: "版本行有多余字段".to_string(),
            });
        }
        if version != CALIBRATION_FORMAT_VERSION {
            return Err(CalibrationError::UnsupportedFormat {
                found: version,
                supported: CALIBRATION_FORMAT_VERSION,
            });
        }

        let mut base_fields = lines[1].split_whitespace();
        let kind = base_fields
            .next()
            .ok_or_else(|| CalibrationError::InvalidFormat {
                detail: "缺少基础变换".to_string(),
            })?;
        let calibrator = match kind {
            "base" => {
                let name = base_fields
                    .next()
                    .ok_or_else(|| CalibrationError::InvalidFormat {
                        detail: "缺少基础变换名称".to_string(),
                    })?;
                match name {
                    "identity" => {
                        if base_fields.next().is_some() {
                            return Err(CalibrationError::InvalidFormat {
                                detail: "identity 不接受参数".to_string(),
                            });
                        }
                        Self::identity()
                    }
                    "platt" => {
                        let a = parse_f32(base_fields.next(), "platt.a")?;
                        let b = parse_f32(base_fields.next(), "platt.b")?;
                        if base_fields.next().is_some() {
                            return Err(CalibrationError::InvalidFormat {
                                detail: "platt 只接受两个参数".to_string(),
                            });
                        }
                        Self::platt(a, b)?
                    }
                    "temperature" => {
                        let temperature = parse_f32(base_fields.next(), "temperature")?;
                        if base_fields.next().is_some() {
                            return Err(CalibrationError::InvalidFormat {
                                detail: "temperature 只接受一个参数".to_string(),
                            });
                        }
                        Self::temperature(temperature)?
                    }
                    other => {
                        return Err(CalibrationError::InvalidFormat {
                            detail: format!("未知基础变换 {other}"),
                        });
                    }
                }
            }
            _ => {
                return Err(CalibrationError::InvalidFormat {
                    detail: "基础变换行必须以 base 开头".to_string(),
                });
            }
        };

        let mut point_header = lines[2].split_whitespace();
        if point_header.next() != Some("points") {
            return Err(CalibrationError::InvalidFormat {
                detail: "缺少 points 行".to_string(),
            });
        }
        let count = point_header
            .next()
            .ok_or_else(|| CalibrationError::InvalidFormat {
                detail: "缺少校准点数".to_string(),
            })?
            .parse::<usize>()
            .map_err(|_| CalibrationError::InvalidFormat {
                detail: "校准点数不是整数".to_string(),
            })?;
        if point_header.next().is_some() {
            return Err(CalibrationError::InvalidFormat {
                detail: "points 行有多余字段".to_string(),
            });
        }
        let available = lines.len() - 3;
        if available != count {
            return Err(CalibrationError::InvalidFormat {
                detail: format!("声明 {count} 个校准点,实际 {available} 个"),
            });
        }
        let mut points = Vec::with_capacity(count);
        for line in &lines[3..] {
            let mut fields = line.split_whitespace();
            let input = parse_f32(fields.next(), "point.input")?;
            let output = parse_f32(fields.next(), "point.output")?;
            if fields.next().is_some() {
                return Err(CalibrationError::InvalidFormat {
                    detail: "校准点有多余字段".to_string(),
                });
            }
            points.push(CalibrationPoint::new(input, output));
        }
        if points.is_empty() {
            Ok(calibrator)
        } else {
            calibrator.with_isotonic(points)
        }
    }
}

/// 校准资产不合法。
#[derive(Clone, Debug, PartialEq)]
pub enum CalibrationError {
    /// 参数不是有限值。
    NonFinite { field: &'static str },
    /// 参数必须严格为正。
    NotPositive { field: &'static str },
    /// 校准点越界。
    PointOutOfRange {
        index: usize,
        field: &'static str,
        value: f32,
    },
    /// 输入点没有严格递增。
    NonIncreasingInput { index: usize },
    /// 输出点下降,破坏单调性。
    DecreasingOutput { index: usize },
    /// 分段表为空。
    EmptyTable,
    /// 文本格式版本不受支持。
    UnsupportedFormat { found: u32, supported: u32 },
    /// 文本格式错误。
    InvalidFormat { detail: String },
}

impl std::fmt::Display for CalibrationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NonFinite { field } => write!(formatter, "calibration {field} is not finite"),
            Self::NotPositive { field } => {
                write!(formatter, "calibration {field} must be positive")
            }
            Self::PointOutOfRange {
                index,
                field,
                value,
            } => write!(
                formatter,
                "calibration point {index} {field} {value} is outside 0..=1"
            ),
            Self::NonIncreasingInput { index } => {
                write!(
                    formatter,
                    "calibration point {index} input is not increasing"
                )
            }
            Self::DecreasingOutput { index } => {
                write!(formatter, "calibration point {index} output decreases")
            }
            Self::EmptyTable => formatter.write_str("calibration table is empty"),
            Self::UnsupportedFormat { found, supported } => write!(
                formatter,
                "calibration format {found} is not supported ({supported})"
            ),
            Self::InvalidFormat { detail } => write!(formatter, "calibration format: {detail}"),
        }
    }
}

impl std::error::Error for CalibrationError {}

fn validate_finite(field: &'static str, value: f32) -> Result<(), CalibrationError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(CalibrationError::NonFinite { field })
    }
}

fn validate_positive(field: &'static str, value: f32) -> Result<(), CalibrationError> {
    validate_finite(field, value)?;
    if value > 0.0 {
        Ok(())
    } else {
        Err(CalibrationError::NotPositive { field })
    }
}

fn validate_table(table: &[CalibrationPoint]) -> Result<(), CalibrationError> {
    if table.is_empty() {
        return Err(CalibrationError::EmptyTable);
    }
    for (index, point) in table.iter().enumerate() {
        if !point.input.is_finite() || !(0.0..=1.0).contains(&point.input) {
            return Err(CalibrationError::PointOutOfRange {
                index,
                field: "input",
                value: point.input,
            });
        }
        if !point.output.is_finite() || !(0.0..=1.0).contains(&point.output) {
            return Err(CalibrationError::PointOutOfRange {
                index,
                field: "output",
                value: point.output,
            });
        }
        if index > 0 {
            let previous = table[index - 1];
            if point.input <= previous.input {
                return Err(CalibrationError::NonIncreasingInput { index });
            }
            if point.output < previous.output {
                return Err(CalibrationError::DecreasingOutput { index });
            }
        }
    }
    Ok(())
}

fn parse_f32(field: Option<&str>, name: &'static str) -> Result<f32, CalibrationError> {
    let value = field
        .ok_or_else(|| CalibrationError::InvalidFormat {
            detail: format!("缺少 {name}"),
        })?
        .parse::<f32>()
        .map_err(|_| CalibrationError::InvalidFormat {
            detail: format!("{name} 不是浮点数"),
        })?;
    validate_finite(name, value)?;
    Ok(value)
}

fn sanitize_probability(probability: f32) -> f32 {
    if probability.is_nan() {
        0.5
    } else {
        probability.clamp(0.0, 1.0)
    }
}

fn logit(probability: f32) -> f32 {
    if probability <= 0.0 {
        f32::NEG_INFINITY
    } else if probability >= 1.0 {
        f32::INFINITY
    } else {
        (probability / (1.0 - probability)).ln()
    }
}

fn sigmoid(value: f32) -> f32 {
    if value.is_nan() {
        return 0.5;
    }
    if value >= 0.0 {
        1.0 / (1.0 + (-value).exp())
    } else {
        let exponential = value.exp();
        exponential / (1.0 + exponential)
    }
}

/// `f64` 版本:[`Calibrator::calibrate_logit`] 的内部计算精度。
/// 分两半算指数,`±inf` 与巨大有限值都不会溢出成 `NaN`。
fn sigmoid_f64(value: f64) -> f64 {
    if value.is_nan() {
        return 0.5;
    }
    if value >= 0.0 {
        1.0 / (1.0 + (-value).exp())
    } else {
        let exponential = value.exp();
        exponential / (1.0 + exponential)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_the_default_and_stays_in_range() {
        let calibrator = Calibrator::default();
        assert!(calibrator.is_identity());
        assert_eq!(calibrator.calibrate_probability(0.25), 0.25);
        assert_eq!(calibrator.calibrate_probability(-3.0), 0.0);
        assert_eq!(calibrator.calibrate_probability(3.0), 1.0);
        assert_eq!(calibrator.calibrate_probability(f32::NAN), 0.5);
        assert_eq!(calibrator.calibrate_probability(f32::INFINITY), 1.0);
        assert_eq!(calibrator.calibrate_probability(f32::NEG_INFINITY), 0.0);
        for p in [0.0, 0.1, 0.5, 0.9, 1.0] {
            let output = calibrator.calibrate_probability(p);
            assert!(output.is_finite());
            assert!((0.0..=1.0).contains(&output));
        }
    }

    #[test]
    fn platt_is_monotone_and_bounded() {
        let calibrator = Calibrator::platt(2.0, -0.5).unwrap();
        let mut previous = f32::NEG_INFINITY;
        for step in 0..=100 {
            let input = step as f32 / 100.0;
            let output = calibrator.calibrate_probability(input);
            assert!(output.is_finite());
            assert!((0.0..=1.0).contains(&output));
            assert!(output >= previous);
            previous = output;
        }
        assert!(calibrator.calibrate_probability(0.0) < 0.5);
        assert!(calibrator.calibrate_probability(1.0) > 0.5);
    }

    #[test]
    fn temperature_scaling_is_monotone() {
        let calibrator = Calibrator::temperature(2.0).unwrap();
        let low = calibrator.calibrate_probability(0.1);
        let high = calibrator.calibrate_probability(0.9);
        assert!(low < 0.5);
        assert!(high > 0.5);
        assert!(low < high);
    }

    #[test]
    fn isotonic_interpolates_and_clamps() {
        let calibrator = Calibrator::isotonic([
            CalibrationPoint::new(0.0, 0.0),
            CalibrationPoint::new(0.5, 0.2),
            CalibrationPoint::new(1.0, 1.0),
        ])
        .unwrap();
        assert_eq!(calibrator.calibrate_probability(-1.0), 0.0);
        assert_eq!(calibrator.calibrate_probability(0.25), 0.1);
        assert_eq!(calibrator.calibrate_probability(0.5), 0.2);
        assert_eq!(calibrator.calibrate_probability(2.0), 1.0);
        assert!(calibrator.calibrate_probability(f32::NAN).is_finite());
        assert_eq!(calibrator.points().len(), 3);
    }

    #[test]
    fn calibration_rejects_non_finite_or_out_of_range_parameters() {
        assert!(matches!(
            Calibrator::platt(f32::NAN, 0.0),
            Err(CalibrationError::NonFinite { .. })
        ));
        assert!(matches!(
            Calibrator::platt(0.0, 0.0),
            Err(CalibrationError::NotPositive { .. })
        ));
        assert!(matches!(
            Calibrator::platt(-1.0, 0.0),
            Err(CalibrationError::NotPositive { .. })
        ));
        assert!(matches!(
            Calibrator::platt(1.0, f32::INFINITY),
            Err(CalibrationError::NonFinite { .. })
        ));
        assert!(matches!(
            Calibrator::temperature(0.0),
            Err(CalibrationError::NotPositive { .. })
        ));
        assert!(matches!(
            Calibrator::temperature(f32::NAN),
            Err(CalibrationError::NonFinite { .. })
        ));
    }

    #[test]
    fn calibration_rejects_bad_tables() {
        assert!(matches!(
            Calibrator::isotonic(std::iter::empty()),
            Err(CalibrationError::EmptyTable)
        ));
        assert!(matches!(
            Calibrator::isotonic([CalibrationPoint::new(-0.1, 0.5)]),
            Err(CalibrationError::PointOutOfRange { field: "input", .. })
        ));
        assert!(matches!(
            Calibrator::isotonic([CalibrationPoint::new(0.5, 1.5)]),
            Err(CalibrationError::PointOutOfRange {
                field: "output",
                ..
            })
        ));
        assert!(matches!(
            Calibrator::isotonic([CalibrationPoint::new(f32::NAN, 0.5)]),
            Err(CalibrationError::PointOutOfRange { field: "input", .. })
        ));
        assert!(matches!(
            Calibrator::isotonic([
                CalibrationPoint::new(0.5, 0.5),
                CalibrationPoint::new(0.5, 0.6),
            ]),
            Err(CalibrationError::NonIncreasingInput { index: 1 })
        ));
        assert!(matches!(
            Calibrator::isotonic([
                CalibrationPoint::new(0.1, 0.6),
                CalibrationPoint::new(0.2, 0.5),
            ]),
            Err(CalibrationError::DecreasingOutput { index: 1 })
        ));
    }

    #[test]
    fn text_round_trip_preserves_parameters() {
        let calibrator = Calibrator::platt(1.5, -0.25)
            .unwrap()
            .with_isotonic([
                CalibrationPoint::new(0.0, 0.1),
                CalibrationPoint::new(0.5, 0.4),
                CalibrationPoint::new(1.0, 0.9),
            ])
            .unwrap();
        let encoded = calibrator.encode_text();
        let decoded = Calibrator::decode_text(&encoded).unwrap();
        assert_eq!(decoded, calibrator);
        assert_eq!(decoded.base_label(), "platt");
        assert_eq!(decoded.points(), calibrator.points());
        for step in 0..=20 {
            let input = step as f32 / 20.0;
            assert_eq!(
                decoded.calibrate_probability(input).to_bits(),
                calibrator.calibrate_probability(input).to_bits()
            );
        }
    }

    #[test]
    fn text_decode_rejects_bad_versions_and_malformed_input() {
        let text = format!("{MAGIC} 99\nbase identity\npoints 0\n");
        assert!(matches!(
            Calibrator::decode_text(&text),
            Err(CalibrationError::UnsupportedFormat { found: 99, .. })
        ));
        assert!(matches!(
            Calibrator::decode_text(""),
            Err(CalibrationError::InvalidFormat { .. })
        ));
        let bad = format!("{MAGIC} 1\nbase platt 1\npoints 0\n");
        assert!(matches!(
            Calibrator::decode_text(&bad),
            Err(CalibrationError::InvalidFormat { .. })
        ));
        let bad = format!("{MAGIC} 1\nbase identity\npoints 2\n0 0\n");
        assert!(matches!(
            Calibrator::decode_text(&bad),
            Err(CalibrationError::InvalidFormat { .. })
        ));
        let bad = format!("{MAGIC} 1\nbase identity\npoints 1\n0.5 0.9\n0.6 0.1\n");
        assert!(matches!(
            Calibrator::decode_text(&bad),
            Err(CalibrationError::InvalidFormat { .. })
        ));
    }

    #[test]
    fn logit_calibration_runs_in_logit_space_and_stays_monotone() {
        // 恒等:直接在 logit 空间做 sigmoid,与 `sigmoid(logit)` 位模式一致。
        let identity = Calibrator::identity();
        for logit in [-30.0f64, -1.0, 0.0, 1.0, 30.0] {
            let expected = 1.0 / (1.0 + (-logit).exp());
            assert_eq!(
                identity.calibrate_logit(logit).to_bits(),
                (expected as f32).to_bits(),
                "logit {logit}"
            );
        }
        assert_eq!(identity.calibrate_logit(0.0f64), 0.5);

        // Platt 与温度:单调不减、全部有限、落在 [0, 1]。
        let calibrators = [
            Calibrator::platt(2.0, -0.5).unwrap(),
            Calibrator::platt(0.25, 1.5).unwrap(),
            Calibrator::temperature(2.0).unwrap(),
            Calibrator::temperature(0.5).unwrap(),
            Calibrator::platt(1.5, 0.0)
                .unwrap()
                .with_isotonic([
                    CalibrationPoint::new(0.0, 0.05),
                    CalibrationPoint::new(0.5, 0.4),
                    CalibrationPoint::new(1.0, 0.95),
                ])
                .unwrap(),
        ];
        for calibrator in calibrators {
            let mut previous = f32::NEG_INFINITY;
            for step in 0..=200 {
                // -10..10 的 logit 网格。
                let logit = -10.0 + f64::from(step) * 0.1;
                let output = calibrator.calibrate_logit(logit);
                assert!(output.is_finite(), "logit {logit} produced {output}");
                assert!((0.0..=1.0).contains(&output));
                assert!(output >= previous, "logit {logit} broke monotonicity");
                previous = output;
            }
            // 单调不减同时意味着不越过中点的顺序。
            assert!(calibrator.calibrate_logit(-8.0f64) <= calibrator.calibrate_logit(8.0f64));
        }
    }

    #[test]
    fn logit_calibration_rejects_nan_and_saturates_infinities() {
        for calibrator in [
            Calibrator::identity(),
            Calibrator::platt(3.0, 1.0).unwrap(),
            Calibrator::temperature(0.001).unwrap(),
        ] {
            // NaN 不是一个极端 logit,而是没有信息:保守回退到 0.5。
            let nan = calibrator.calibrate_logit(f64::NAN);
            assert!(nan.is_finite());
            assert!((0.0..=1.0).contains(&nan));
            // ±inf 只给确定的单调极限,不产生 NaN/内部分母为 0。
            assert_eq!(calibrator.calibrate_logit(f64::NEG_INFINITY), 0.0);
            assert_eq!(calibrator.calibrate_logit(f64::INFINITY), 1.0);
            // 巨大有限值也不溢出。
            for logit in [1.0e300f64, -1.0e300f64, f64::MAX, f64::MIN] {
                let output = calibrator.calibrate_logit(logit);
                assert!(output.is_finite(), "logit {logit} produced {output}");
                assert!((0.0..=1.0).contains(&output));
            }
            // 旧 f32 调用点仍然可用。
            assert!(calibrator.calibrate_logit(0.5f32).is_finite());
        }
    }

    #[test]
    fn extremes_never_produce_non_finite_output() {
        let calibrators = [
            Calibrator::identity(),
            Calibrator::platt(10.0, 4.0).unwrap(),
            Calibrator::platt(0.001, -4.0).unwrap(),
            Calibrator::temperature(0.001).unwrap(),
            Calibrator::temperature(1000.0).unwrap(),
        ];
        for calibrator in calibrators {
            for probability in [
                f32::NEG_INFINITY,
                -1.0,
                -0.0,
                0.0,
                1e-30,
                0.5,
                1.0 - 1e-7,
                1.0,
                2.0,
                f32::INFINITY,
                f32::NAN,
            ] {
                let output = calibrator.calibrate_probability(probability);
                assert!(output.is_finite(), "probability {probability}");
                assert!((0.0..=1.0).contains(&output));
            }
            for logit in [
                f32::NEG_INFINITY,
                -1e30,
                -1.0,
                0.0,
                1.0,
                1e30,
                f32::INFINITY,
                f32::NAN,
            ] {
                let output = calibrator.calibrate_logit(logit);
                assert!(output.is_finite(), "logit {logit}");
                assert!((0.0..=1.0).contains(&output));
            }
        }
    }
}
