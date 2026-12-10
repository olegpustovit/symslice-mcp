use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SymbolKind {
    Function,
    Class,
    Method,
    Constant,
    Type,
    Template,
    Import,
    Reexport,
}

impl SymbolKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Class => "class",
            Self::Method => "method",
            Self::Constant => "constant",
            Self::Type => "type",
            Self::Template => "template",
            Self::Import => "import",
            Self::Reexport => "reexport",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        [
            Self::Function,
            Self::Class,
            Self::Method,
            Self::Constant,
            Self::Type,
            Self::Template,
            Self::Import,
            Self::Reexport,
        ]
        .into_iter()
        .find(|kind| kind.as_str() == value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractionTier {
    CuratedQueryPack,
    GenericAstFallback,
    ManualOverride,
    Profiled,
}

impl ExtractionTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CuratedQueryPack => "curated_query_pack",
            Self::GenericAstFallback => "generic_ast_fallback",
            Self::ManualOverride => "manual_override",
            Self::Profiled => "profiled",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        [
            Self::CuratedQueryPack,
            Self::GenericAstFallback,
            Self::ManualOverride,
            Self::Profiled,
        ]
        .into_iter()
        .find(|kind| kind.as_str() == value)
    }

    /// Coarse quality for analysis and retrieval (REFACTOR_PLAN: typed, not numeric).
    #[must_use]
    pub fn fact_quality(self) -> FactQuality {
        match self {
            ExtractionTier::CuratedQueryPack => FactQuality::TrustedStructural,
            ExtractionTier::GenericAstFallback | ExtractionTier::Profiled => {
                FactQuality::BaselineStructural
            }
            ExtractionTier::ManualOverride => FactQuality::Heuristic,
        }
    }
}

/// Structural vs heuristic contribution of indexed symbol facts (decision §3 in REFACTOR_PLAN).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactQuality {
    /// Curated query pack (or equivalent) with no heuristic merge in the primary path.
    TrustedStructural,
    /// Grammar-backed structural path that is not a curated pack (generic AST, profiled alias base).
    BaselineStructural,
    /// Residual manual / regex / text fallbacks and similar.
    Heuristic,
}

impl FactQuality {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TrustedStructural => "trusted_structural",
            Self::BaselineStructural => "baseline_structural",
            Self::Heuristic => "heuristic",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        [
            Self::TrustedStructural,
            Self::BaselineStructural,
            Self::Heuristic,
        ]
        .into_iter()
        .find(|kind| kind.as_str() == value)
    }

    /// Facts suitable as primary evidence for graph, dead-code, and strict quality analysis.
    #[must_use]
    pub fn suitable_for_strict_analysis(self) -> bool {
        matches!(
            self,
            FactQuality::TrustedStructural | FactQuality::BaselineStructural
        )
    }
}

macro_rules! symbol_string_conversions {
    ($($kind:ty),+ $(,)?) => {$(
        impl std::str::FromStr for $kind {
            type Err = &'static str;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::from_db(value).ok_or("unknown symbolic value")
            }
        }

        impl From<$kind> for &'static str {
            fn from(value: $kind) -> Self {
                value.as_str()
            }
        }
    )+};
}

symbol_string_conversions!(SymbolKind, ExtractionTier, FactQuality);

#[cfg(test)]
mod tests {
    use super::{ExtractionTier, FactQuality};

    #[test]
    fn extraction_tier_fact_quality_mapping() {
        assert_eq!(
            ExtractionTier::CuratedQueryPack.fact_quality(),
            FactQuality::TrustedStructural
        );
        assert_eq!(
            ExtractionTier::GenericAstFallback.fact_quality(),
            FactQuality::BaselineStructural
        );
        assert_eq!(
            ExtractionTier::Profiled.fact_quality(),
            FactQuality::BaselineStructural
        );
        assert_eq!(
            ExtractionTier::ManualOverride.fact_quality(),
            FactQuality::Heuristic
        );
    }

    #[test]
    fn strict_analysis_gate_excludes_heuristic_only_tier() {
        assert!(FactQuality::TrustedStructural.suitable_for_strict_analysis());
        assert!(FactQuality::BaselineStructural.suitable_for_strict_analysis());
        assert!(!FactQuality::Heuristic.suitable_for_strict_analysis());
    }
}
