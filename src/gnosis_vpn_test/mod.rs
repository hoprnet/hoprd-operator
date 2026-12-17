pub mod gnosis_vpn_test_run_controller;
pub mod gnosis_vpn_test_run_resource;
pub mod gnosis_vpn_test_scenario_resource;

/// The CRDs of the chart are written by hand: these tests fail when a field of the Rust types and the schema of the chart do not match
#[cfg(test)]
mod crd_in_chart {
    use super::gnosis_vpn_test_run_resource::GnosisVPNTestRun;
    use super::gnosis_vpn_test_scenario_resource::GnosisVPNTestScenario;
    use kube::CustomResourceExt;
    use serde_json::Value;
    use std::collections::BTreeSet;

    /// Paths of all the properties of a schema, such as `spec.client.vm.memory` (arrays are walked through `items`)
    fn property_paths(schema: &Value, prefix: &str, paths: &mut BTreeSet<String>) {
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (name, property) in properties {
                let path = if prefix.is_empty() { name.clone() } else { format!("{prefix}.{name}") };
                paths.insert(path.clone());
                property_paths(property, &path, paths);
            }
        }
        if let Some(items) = schema.get("items") {
            property_paths(items, prefix, paths);
        }
    }

    fn schema_of(crd: &Value) -> Value {
        crd.pointer("/spec/versions/0/schema/openAPIV3Schema").cloned().unwrap_or(Value::Null)
    }

    fn paths_of(crd: &Value) -> BTreeSet<String> {
        let mut paths = BTreeSet::new();
        property_paths(&schema_of(crd), "", &mut paths);
        paths
    }

    fn chart_crd(file: &str) -> Value {
        let path = format!("{}/charts/hoprd-crds/templates/{file}", env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("cannot read {path}: {error}"));
        serde_yml::from_str(&text).unwrap_or_else(|error| panic!("{path} is not YAML: {error}"))
    }

    fn derived_crd<T: CustomResourceExt>() -> Value {
        serde_json::to_value(T::crd()).unwrap_or(Value::Null)
    }

    #[test]
    fn the_chart_describes_the_fields_of_gnosisvpntestscenario() {
        assert_eq!(paths_of(&chart_crd("gnosis-vpn-test-scenario.yaml")), paths_of(&derived_crd::<GnosisVPNTestScenario>()));
    }

    #[test]
    fn the_chart_describes_the_fields_of_gnosisvpntestrun() {
        assert_eq!(paths_of(&chart_crd("gnosis-vpn-test-run.yaml")), paths_of(&derived_crd::<GnosisVPNTestRun>()));
    }

    #[test]
    fn the_spec_of_a_run_is_immutable() {
        let rules = chart_crd("gnosis-vpn-test-run.yaml")
            .pointer("/spec/versions/0/schema/openAPIV3Schema/properties/spec/x-kubernetes-validations")
            .cloned();
        assert!(rules.is_some_and(|rules| rules.to_string().contains("self == oldSelf")));
    }

    #[test]
    fn the_chart_names_the_crds_after_the_kinds() {
        let chart = chart_crd("gnosis-vpn-test-run.yaml");
        let derived = derived_crd::<GnosisVPNTestRun>();
        assert_eq!(chart.pointer("/metadata/name"), derived.pointer("/metadata/name"));
        assert_eq!(chart.pointer("/spec/names/kind"), derived.pointer("/spec/names/kind"));
        assert_eq!(chart.pointer("/spec/versions/0/name"), derived.pointer("/spec/versions/0/name"));
    }
}
