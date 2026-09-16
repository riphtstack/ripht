#![cfg(feature = "ast")]

use ripht::ast::{
    DiagnosticLocation, DiagnosticLocationError, DiagnosticProvenance, DiagnosticRecord,
    DiagnosticRecordError, DiagnosticRecordField, DiagnosticSeverity, DiagnosticSource,
    DiagnosticSpan,
};

#[test]
fn diagnostic_records_preserve_generic_source_facts() {
    let span = DiagnosticSpan::new(12, 3, 12, 8).expect("valid source range");
    let source_location = DiagnosticLocation::source(span.clone());

    assert_eq!(source_location.file_name(), None);
    assert_eq!(source_location.span(), Some(&span));

    let location =
        DiagnosticLocation::in_file("src/Example.php", Some(span)).expect("valid file location");
    let source = DiagnosticSource::new(7, "source-fingerprint").expect("valid source identity");
    let provenance = DiagnosticProvenance::new("phpstan")
        .expect("valid analyzer")
        .with_rule("argument")
        .expect("valid rule")
        .with_identifier("argument.type")
        .expect("valid identifier");
    let record = DiagnosticRecord::new(
        "argument.type",
        DiagnosticSeverity::Error,
        "Expected string.",
        location,
        source,
        provenance,
    )
    .expect("valid diagnostic record");

    assert_eq!(record.code(), "argument.type");
    assert_eq!(record.severity(), DiagnosticSeverity::Error);
    assert_eq!(record.message(), "Expected string.");
    assert_eq!(record.location().file_name(), Some("src/Example.php"));
    assert_eq!(
        record.location().span().map(DiagnosticSpan::start_line),
        Some(12)
    );
    assert_eq!(record.source().generation(), 7);
    assert_eq!(record.source().fingerprint(), "source-fingerprint");
    assert_eq!(record.provenance().analyzer(), "phpstan");
    assert_eq!(record.provenance().rule(), Some("argument"));
    assert_eq!(record.provenance().identifier(), Some("argument.type"));
    assert_eq!(
        serde_json::to_value(&record).expect("serialize diagnostic record"),
        serde_json::json!({
            "code": "argument.type",
            "severity": "error",
            "message": "Expected string.",
            "location": {
                "file": "src/Example.php",
                "span": {
                    "start_line": 12,
                    "start_column": 3,
                    "end_line": 12,
                    "end_column": 8
                }
            },
            "source": {
                "generation": 7,
                "fingerprint": "source-fingerprint"
            },
            "provenance": {
                "analyzer": "phpstan",
                "rule": "argument",
                "identifier": "argument.type"
            }
        }),
    );
}

#[test]
fn malformed_diagnostic_locations_are_typed_failures() {
    assert_eq!(
        DiagnosticSpan::new(0, 1, 1, 1),
        Err(DiagnosticLocationError::ZeroLine),
    );
    assert_eq!(
        DiagnosticSpan::new(1, 0, 1, 1),
        Err(DiagnosticLocationError::ZeroColumn),
    );
    assert_eq!(
        DiagnosticSpan::new(3, 2, 2, 9),
        Err(DiagnosticLocationError::EndBeforeStart),
    );
    assert_eq!(
        DiagnosticLocation::file(""),
        Err(DiagnosticLocationError::EmptyFile),
    );
    assert_eq!(
        DiagnosticLocation::file("src/Foo\0.php"),
        Err(DiagnosticLocationError::FileContainsNul),
    );
}

#[test]
fn malformed_diagnostic_facts_are_typed_failures() {
    assert_eq!(
        DiagnosticSource::new(0, "abc"),
        Err(DiagnosticRecordError::ZeroGeneration),
    );
    assert_eq!(
        DiagnosticSource::new(1, ""),
        Err(DiagnosticRecordError::Empty {
            field: DiagnosticRecordField::Fingerprint,
        }),
    );
    assert_eq!(
        DiagnosticSource::new(1, "abc\0def"),
        Err(DiagnosticRecordError::ContainsNul {
            field: DiagnosticRecordField::Fingerprint,
        }),
    );
    assert_eq!(
        DiagnosticProvenance::new(""),
        Err(DiagnosticRecordError::Empty {
            field: DiagnosticRecordField::Analyzer,
        }),
    );
    assert_eq!(
        DiagnosticProvenance::new("php\0stan"),
        Err(DiagnosticRecordError::ContainsNul {
            field: DiagnosticRecordField::Analyzer,
        }),
    );
    assert_eq!(
        DiagnosticProvenance::new("mago")
            .expect("valid analyzer")
            .with_rule(""),
        Err(DiagnosticRecordError::Empty {
            field: DiagnosticRecordField::Rule,
        }),
    );
    assert_eq!(
        DiagnosticProvenance::new("mago")
            .expect("valid analyzer")
            .with_identifier("type\0error"),
        Err(DiagnosticRecordError::ContainsNul {
            field: DiagnosticRecordField::Identifier,
        }),
    );

    let source = DiagnosticSource::new(1, "abc").expect("valid source identity");
    let provenance = DiagnosticProvenance::new("mago").expect("valid analyzer");
    assert_eq!(
        DiagnosticRecord::new(
            "",
            DiagnosticSeverity::Error,
            "Unexpected token.",
            DiagnosticLocation::project(),
            source.clone(),
            provenance.clone(),
        ),
        Err(DiagnosticRecordError::Empty {
            field: DiagnosticRecordField::Code,
        }),
    );
    assert_eq!(
        DiagnosticRecord::new(
            "mago\0parse",
            DiagnosticSeverity::Error,
            "Unexpected token.",
            DiagnosticLocation::project(),
            source.clone(),
            provenance.clone(),
        ),
        Err(DiagnosticRecordError::ContainsNul {
            field: DiagnosticRecordField::Code,
        }),
    );
    assert_eq!(
        DiagnosticRecord::new(
            "mago.parse",
            DiagnosticSeverity::Error,
            "",
            DiagnosticLocation::project(),
            source.clone(),
            provenance.clone(),
        ),
        Err(DiagnosticRecordError::Empty {
            field: DiagnosticRecordField::Message,
        }),
    );
    assert_eq!(
        DiagnosticRecord::new(
            "mago.parse",
            DiagnosticSeverity::Error,
            "Unexpected\0token.",
            DiagnosticLocation::project(),
            source,
            provenance,
        ),
        Err(DiagnosticRecordError::ContainsNul {
            field: DiagnosticRecordField::Message,
        }),
    );
}
