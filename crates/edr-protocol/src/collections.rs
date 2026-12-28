//! EDR Collection types.
//!
//! Collections represent datasets available through the EDR API.
//! For weather models, collections are typically grouped by level type
//! (e.g., isobaric, surface, height above ground).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::parameters::Parameter;
use crate::types::{Extent, Link, LinkVariables};

/// A list of collections available from the EDR API.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CollectionList {
    /// Links to related resources.
    pub links: Vec<Link>,

    /// The collections.
    pub collections: Vec<Collection>,
}

impl CollectionList {
    /// Create a new collection list.
    pub fn new(collections: Vec<Collection>, base_url: &str) -> Self {
        Self {
            links: vec![Link::new(format!("{}/collections", base_url), "self")
                .with_type("application/json")],
            collections,
        }
    }
}

/// An EDR collection representing a dataset or data source.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Collection {
    /// Unique identifier for the collection.
    pub id: String,

    /// Human-readable title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,

    /// Detailed description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Keywords for discovery.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keywords: Option<Vec<String>>,

    /// Links to related resources.
    pub links: Vec<Link>,

    /// Spatial, temporal, and vertical extent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extent: Option<Extent>,

    /// Available query types and their links.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_queries: Option<DataQueries>,

    /// Coordinate reference systems supported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crs: Option<Vec<String>>,

    /// Output formats supported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_formats: Option<Vec<String>>,

    /// Parameters available in this collection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameter_names: Option<HashMap<String, Parameter>>,

    /// Where this collection's optional per-feature `conditions` data
    /// exists (EDR extension member). Absent for collections that have no
    /// such data. See [`ConditionsCoverage`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions_coverage: Option<ConditionsCoverage>,
}

/// Where a feature collection's optional `conditions` enrichment exists.
///
/// A coarse, machine-readable hint so a client can grey out or hide the
/// "conditions" UI for features outside the covered region without first
/// fetching them. It is deliberately a *rectangle*: the real coverage can
/// have nodata pockets (e.g. the rotated-grid corners), so the
/// authoritative per-feature signal is whether a feature actually carries a
/// `conditions` block and what its `confidence` is.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConditionsCoverage {
    /// `[minLon, minLat, maxLon, maxLat]` in CRS:84.
    pub bbox: [f64; 4],

    /// Human-readable note about what the coverage means / its limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl Collection {
    /// Create a new collection with required fields.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: None,
            description: None,
            keywords: None,
            links: Vec::new(),
            extent: None,
            data_queries: None,
            crs: None,
            output_formats: None,
            parameter_names: None,
            conditions_coverage: None,
        }
    }

    /// Set the title.
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Set the description.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the conditions coverage (feature collections with optional
    /// per-feature `conditions` data).
    pub fn with_conditions_coverage(mut self, coverage: ConditionsCoverage) -> Self {
        self.conditions_coverage = Some(coverage);
        self
    }

    /// Set the extent.
    pub fn with_extent(mut self, extent: Extent) -> Self {
        self.extent = Some(extent);
        self
    }

    /// Set the data queries.
    pub fn with_data_queries(mut self, queries: DataQueries) -> Self {
        self.data_queries = Some(queries);
        self
    }

    /// Add links.
    pub fn with_links(mut self, links: Vec<Link>) -> Self {
        self.links = links;
        self
    }

    /// Set supported CRS.
    pub fn with_crs(mut self, crs: Vec<String>) -> Self {
        self.crs = Some(crs);
        self
    }

    /// Set output formats.
    pub fn with_output_formats(mut self, formats: Vec<String>) -> Self {
        self.output_formats = Some(formats);
        self
    }

    /// Set parameters.
    pub fn with_parameters(mut self, params: HashMap<String, Parameter>) -> Self {
        self.parameter_names = Some(params);
        self
    }

    /// Build standard links for a collection.
    ///
    /// Per OGC EDR spec (Abstract Test 15), collections MUST have a link with
    /// rel="data" or rel="collection" that points to the collection itself.
    /// For locations support, we add a link with rel="items" pointing to the
    /// locations endpoint (per OGC EDR spec example for Location Query).
    pub fn build_links(&mut self, base_url: &str) {
        let collection_url = format!("{}/collections/{}", base_url, self.id);
        self.links = vec![
            Link::new(&collection_url, "self").with_type("application/json"),
            // Add "collection" rel link pointing to self (required by OGC EDR spec)
            Link::new(&collection_url, "collection")
                .with_type("application/json")
                .with_title("This collection"),
            Link::new(base_url, "root").with_type("application/json"),
        ];

        // Add instance link if collection supports instances
        self.links.push(
            Link::new(format!("{}/instances", collection_url), "instances")
                .with_type("application/json")
                .with_title("Model run instances"),
        );

        // Add locations link with rel="items" (required for OGC GeoJSON conformance test)
        // The test looks for collections that "offer Locations resources" via items link
        self.links.push(
            Link::new(format!("{}/locations", collection_url), "items")
                .with_type("application/geo+json")
                .with_title("Locations"),
        );
    }

    /// Standard links for a feature collection that is read through its own `/items`: the links
    /// of [`Self::build_links`], except that `rel="items"` points at `{collection}/items` and
    /// there is no `instances` link (no model runs) and no `locations` one (the generic named
    /// locations hold none of this collection's features, so their URLs are 404s).
    pub fn build_items_links(&mut self, base_url: &str) {
        let collection_url = format!("{}/collections/{}", base_url, self.id);
        self.links = vec![
            Link::new(&collection_url, "self").with_type("application/json"),
            Link::new(&collection_url, "collection")
                .with_type("application/json")
                .with_title("This collection"),
            Link::new(base_url, "root").with_type("application/json"),
            Link::new(format!("{}/items", collection_url), "items")
                .with_type("application/geo+json")
                .with_title("Items"),
        ];
    }
}

/// Supported data query types for a collection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct DataQueries {
    /// Position query (point sampling).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<QueryDescription>,

    /// Area query (polygon sampling).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area: Option<QueryDescription>,

    /// Cube query (bbox + vertical).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cube: Option<QueryDescription>,

    /// Trajectory query (line sampling).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trajectory: Option<QueryDescription>,

    /// Corridor query (buffered trajectory).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corridor: Option<QueryDescription>,

    /// Radius query (circle around point).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub radius: Option<QueryDescription>,

    /// Locations query (named locations).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locations: Option<QueryDescription>,
}

/// Default output formats for EDR queries.
/// Includes "GeoJSON" short form for OGC ETS test compatibility
/// (the validateResponseForEDRGeoJSON test checks for equalsIgnoreCase("GeoJSON")).
fn default_output_formats() -> Vec<String> {
    vec![
        "application/vnd.cov+json".to_string(),
        "application/geo+json".to_string(),
        "GeoJSON".to_string(),
    ]
}

/// Output formats of a collection that only returns GeoJSON.
pub fn geojson_output_formats() -> Vec<String> {
    vec!["application/geo+json".to_string(), "GeoJSON".to_string()]
}

/// Output formats for locations queries.
/// Includes "GeoJSON" short form for OGC ETS test compatibility
/// (the test checks for equalsIgnoreCase("GeoJSON")).
fn locations_output_formats() -> Vec<String> {
    vec![
        "application/vnd.cov+json".to_string(),
        "application/geo+json".to_string(),
        "GeoJSON".to_string(),
    ]
}

impl DataQueries {
    /// Create a new DataQueries with position query enabled.
    pub fn with_position(base_url: &str, collection_id: &str) -> Self {
        Self {
            position: Some(QueryDescription {
                link: Link::new(
                    format!("{}/collections/{}/position", base_url, collection_id),
                    "data",
                )
                .with_type("application/vnd.cov+json")
                .with_title("Position query")
                .with_variables(LinkVariables {
                    query_type: Some("position".to_string()),
                    output_formats: Some(default_output_formats()),
                    ..Default::default()
                }),
            }),
            ..Default::default()
        }
    }

    /// Add area query support.
    pub fn with_area(mut self, base_url: &str, collection_id: &str) -> Self {
        self.area = Some(QueryDescription {
            link: Link::new(
                format!("{}/collections/{}/area", base_url, collection_id),
                "data",
            )
            .with_type("application/vnd.cov+json")
            .with_title("Area query")
            .with_variables(LinkVariables {
                query_type: Some("area".to_string()),
                output_formats: Some(default_output_formats()),
                ..Default::default()
            }),
        });
        self
    }

    /// Add cube query support.
    pub fn with_cube(mut self, base_url: &str, collection_id: &str) -> Self {
        self.cube = Some(QueryDescription {
            link: Link::new(
                format!("{}/collections/{}/cube", base_url, collection_id),
                "data",
            )
            .with_type("application/vnd.cov+json")
            .with_title("Cube query")
            .with_variables(LinkVariables {
                query_type: Some("cube".to_string()),
                output_formats: Some(default_output_formats()),
                ..Default::default()
            }),
        });
        self
    }

    /// Add radius query support.
    pub fn with_radius(mut self, base_url: &str, collection_id: &str) -> Self {
        self.radius = Some(QueryDescription {
            link: Link::new(
                format!("{}/collections/{}/radius", base_url, collection_id),
                "data",
            )
            .with_type("application/vnd.cov+json")
            .with_title("Radius query")
            .with_variables(LinkVariables {
                query_type: Some("radius".to_string()),
                output_formats: Some(default_output_formats()),
                ..Default::default()
            }),
        });
        self
    }

    /// Add trajectory query support.
    pub fn with_trajectory(mut self, base_url: &str, collection_id: &str) -> Self {
        self.trajectory = Some(QueryDescription {
            link: Link::new(
                format!("{}/collections/{}/trajectory", base_url, collection_id),
                "data",
            )
            .with_type("application/vnd.cov+json")
            .with_title("Trajectory query")
            .with_variables(LinkVariables {
                query_type: Some("trajectory".to_string()),
                output_formats: Some(default_output_formats()),
                ..Default::default()
            }),
        });
        self
    }

    /// Add corridor query support.
    ///
    /// Per OGC EDR spec, corridor queries must advertise supported width_units and height_units.
    pub fn with_corridor(mut self, base_url: &str, collection_id: &str) -> Self {
        self.corridor = Some(QueryDescription {
            link: Link::new(
                format!("{}/collections/{}/corridor", base_url, collection_id),
                "data",
            )
            .with_type("application/vnd.cov+json")
            .with_title(
                "Corridor query (not sampled vertically: one level per waypoint, \
                 whatever corridor-height is)",
            )
            .with_variables(LinkVariables {
                query_type: Some("corridor".to_string()),
                // the corridor has a width only: see `LinkVariables::vertical_sampling`
                vertical_sampling: Some(false),
                output_formats: Some(default_output_formats()),
                // Supported width units (distance units)
                width_units: Some(vec![
                    "km".to_string(),
                    "m".to_string(),
                    "mi".to_string(),
                    "nm".to_string(),
                ]),
                // Supported height units (distance + pressure units)
                height_units: Some(vec![
                    "m".to_string(),
                    "km".to_string(),
                    "hPa".to_string(),
                    "mb".to_string(),
                ]),
            }),
        });
        self
    }

    /// Advertise GeoJSON as the only output format of every query added so far, for a collection
    /// that never answers in CoverageJSON: link type `application/geo+json` and the output formats
    /// `application/geo+json` and the `GeoJSON` short form (see `default_output_formats`).
    pub fn geojson_only(mut self) -> Self {
        let queries = [
            &mut self.position,
            &mut self.area,
            &mut self.cube,
            &mut self.trajectory,
            &mut self.corridor,
            &mut self.radius,
            &mut self.locations,
        ];
        for q in queries.into_iter().flatten() {
            q.link.type_ = Some("application/geo+json".to_string());
            if let Some(v) = q.link.variables.as_mut() {
                v.output_formats = Some(geojson_output_formats());
            }
        }
        self
    }

    /// Add locations query support.
    ///
    /// Locations allow querying data at pre-defined named points of interest
    /// (e.g., airports, cities, weather stations) using human-readable identifiers.
    pub fn with_locations(mut self, base_url: &str, collection_id: &str) -> Self {
        self.locations = Some(QueryDescription {
            link: Link::new(
                format!("{}/collections/{}/locations", base_url, collection_id),
                "data",
            )
            .with_type("application/geo+json")
            .with_title("Locations query")
            .with_variables(LinkVariables {
                query_type: Some("locations".to_string()),
                // Use locations_output_formats which includes "GeoJSON" for OGC ETS compatibility
                output_formats: Some(locations_output_formats()),
                ..Default::default()
            }),
        });
        self
    }
}

/// Description of a query endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QueryDescription {
    /// Link to the query endpoint.
    /// The link's `variables` field contains output_formats and query-specific settings.
    pub link: Link,
}

/// A list of instances (model runs) for a collection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InstanceList {
    /// Links to related resources.
    pub links: Vec<Link>,

    /// The instances.
    pub instances: Vec<Instance>,
}

impl InstanceList {
    /// Create a new instance list.
    pub fn new(instances: Vec<Instance>, base_url: &str, collection_id: &str) -> Self {
        Self {
            links: vec![
                Link::new(
                    format!("{}/collections/{}/instances", base_url, collection_id),
                    "self",
                )
                .with_type("application/json"),
                Link::new(
                    format!("{}/collections/{}", base_url, collection_id),
                    "collection",
                )
                .with_type("application/json"),
            ],
            instances,
        }
    }
}

/// An instance represents a specific version of a collection,
/// typically a model run in the context of weather data.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Instance {
    /// Unique identifier for the instance (usually ISO8601 datetime).
    pub id: String,

    /// Human-readable title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,

    /// Detailed description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Links to related resources.
    pub links: Vec<Link>,

    /// Temporal extent specific to this instance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extent: Option<Extent>,

    /// Data queries available for this instance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_queries: Option<DataQueries>,
}

impl Instance {
    /// Create a new instance.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: None,
            description: None,
            links: Vec::new(),
            extent: None,
            data_queries: None,
        }
    }

    /// Set the title.
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Set the extent.
    pub fn with_extent(mut self, extent: Extent) -> Self {
        self.extent = Some(extent);
        self
    }

    /// Set data queries.
    pub fn with_data_queries(mut self, queries: DataQueries) -> Self {
        self.data_queries = Some(queries);
        self
    }

    /// Build standard links for an instance.
    pub fn build_links(&mut self, base_url: &str, collection_id: &str) {
        let instance_url = format!(
            "{}/collections/{}/instances/{}",
            base_url, collection_id, self.id
        );
        self.links = vec![
            Link::new(&instance_url, "self").with_type("application/json"),
            Link::new(
                format!("{}/collections/{}", base_url, collection_id),
                "collection",
            )
            .with_type("application/json"),
        ];
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn conditions_coverage_is_serialized_when_set() {
        let c = Collection::new("trails").with_conditions_coverage(ConditionsCoverage {
            bbox: [-106.0, 38.5, -104.3, 40.8],
            description: Some("Front Range".to_string()),
        });
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(
            v["conditions_coverage"]["bbox"],
            serde_json::json!([-106.0, 38.5, -104.3, 40.8])
        );
        assert_eq!(v["conditions_coverage"]["description"], "Front Range");
    }

    #[test]
    fn conditions_coverage_is_omitted_when_absent() {
        // Every other collection's response must be byte-for-byte unchanged
        // by this additive member -- no `"conditions_coverage": null`.
        let v = serde_json::to_value(Collection::new("hrrr-surface")).unwrap();
        assert!(v.get("conditions_coverage").is_none());
    }

    #[test]
    fn collection_without_conditions_coverage_still_deserializes() {
        // Older serialized collections (no such member) must still parse.
        let c: Collection =
            serde_json::from_str(r#"{"id":"x","links":[]}"#).expect("must deserialize");
        assert!(c.conditions_coverage.is_none());
    }

    use super::*;

    #[test]
    fn test_collection_builder() {
        let collection = Collection::new("hrrr-isobaric")
            .with_title("HRRR Isobaric Levels")
            .with_description("Upper-air parameters on pressure levels");

        assert_eq!(collection.id, "hrrr-isobaric");
        assert_eq!(collection.title, Some("HRRR Isobaric Levels".to_string()));
        assert_eq!(
            collection.description,
            Some("Upper-air parameters on pressure levels".to_string())
        );
    }

    #[test]
    fn test_collection_build_links() {
        let mut collection = Collection::new("hrrr-surface");
        collection.build_links("http://localhost:8083/edr");

        assert!(collection.links.len() >= 3);
        assert!(collection.links.iter().any(|l| l.rel == "self"));
        assert!(collection.links.iter().any(|l| l.rel == "collection")); // OGC EDR requirement
        assert!(collection.links.iter().any(|l| l.rel == "instances"));
    }

    #[test]
    fn items_links_point_at_items_and_advertise_no_instances_or_locations() {
        let mut c = Collection::new("nws-alerts");
        c.build_items_links("http://localhost:8083/edr");
        let href = |rel: &str| {
            c.links
                .iter()
                .find(|l| l.rel == rel)
                .map(|l| l.href.as_str())
        };
        assert_eq!(
            href("items"),
            Some("http://localhost:8083/edr/collections/nws-alerts/items")
        );
        assert_eq!(
            href("self"),
            Some("http://localhost:8083/edr/collections/nws-alerts")
        );
        assert!(href("collection").is_some() && href("root").is_some()); // OGC EDR requirement
        assert!(href("instances").is_none());
        assert!(c.links.iter().all(|l| !l.href.contains("/locations")));
        let items = c.links.iter().find(|l| l.rel == "items").unwrap();
        assert_eq!(items.type_.as_deref(), Some("application/geo+json"));
    }

    #[test]
    fn geojson_only_replaces_the_coveragejson_advertising() {
        let q = DataQueries::with_position("http://x/edr", "alerts")
            .with_area("http://x/edr", "alerts")
            .with_radius("http://x/edr", "alerts")
            .geojson_only();
        for d in [&q.position, &q.area, &q.radius] {
            let link = &d.as_ref().unwrap().link;
            assert_eq!(link.type_.as_deref(), Some("application/geo+json"));
            assert_eq!(
                link.variables.as_ref().unwrap().output_formats,
                Some(vec!["application/geo+json".into(), "GeoJSON".into()])
            );
        }
        assert!(q.position.unwrap().link.href.ends_with("/alerts/position"));
        // queries that were not added stay absent
        assert!(q.cube.is_none() && q.locations.is_none());
        // the default stays CoverageJSON for everyone else
        let d = DataQueries::with_position("http://x/edr", "gfs");
        let link = d.position.unwrap().link;
        assert_eq!(link.type_.as_deref(), Some("application/vnd.cov+json"));
    }

    #[test]
    fn test_collection_serialization() {
        let collection = Collection::new("test-collection")
            .with_title("Test Collection")
            .with_crs(vec!["CRS:84".to_string(), "EPSG:4326".to_string()])
            .with_output_formats(vec!["application/vnd.cov+json".to_string()]);

        let json = serde_json::to_string_pretty(&collection).unwrap();
        assert!(
            json.contains("\"id\": \"test-collection\"")
                || json.contains("\"id\":\"test-collection\"")
        );
        assert!(
            json.contains("\"title\": \"Test Collection\"")
                || json.contains("\"title\":\"Test Collection\"")
        );
        assert!(json.contains("\"crs\""));
        assert!(json.contains("CRS:84"));
    }

    #[test]
    fn test_collection_list() {
        let collections = vec![
            Collection::new("col1").with_title("Collection 1"),
            Collection::new("col2").with_title("Collection 2"),
        ];

        let list = CollectionList::new(collections, "http://localhost:8083/edr");
        assert_eq!(list.collections.len(), 2);
        assert!(list.links.iter().any(|l| l.rel == "self"));
    }

    #[test]
    fn test_data_queries() {
        let queries = DataQueries::with_position("http://localhost:8083/edr", "hrrr-surface")
            .with_area("http://localhost:8083/edr", "hrrr-surface")
            .with_cube("http://localhost:8083/edr", "hrrr-surface");

        assert!(queries.position.is_some());
        assert!(queries.area.is_some());
        assert!(queries.cube.is_some());
        assert!(queries.trajectory.is_none());

        let json = serde_json::to_string_pretty(&queries).unwrap();
        assert!(json.contains("\"position\""));
        assert!(json.contains("\"area\""));
        assert!(json.contains("\"cube\""));
        assert!(!json.contains("\"trajectory\""));
    }

    #[test]
    fn test_instance() {
        let mut instance =
            Instance::new("2024-12-29T12:00:00Z").with_title("HRRR Run 2024-12-29 12Z");

        instance.build_links("http://localhost:8083/edr", "hrrr-isobaric");

        assert_eq!(instance.id, "2024-12-29T12:00:00Z");
        assert!(instance.links.iter().any(|l| l.rel == "self"));
        assert!(instance.links.iter().any(|l| l.rel == "collection"));
    }

    #[test]
    fn test_instance_list() {
        let instances = vec![
            Instance::new("2024-12-29T12:00:00Z"),
            Instance::new("2024-12-29T06:00:00Z"),
        ];

        let list = InstanceList::new(instances, "http://localhost:8083/edr", "hrrr-isobaric");
        assert_eq!(list.instances.len(), 2);
        assert!(list.links.iter().any(|l| l.rel == "self"));
        assert!(list.links.iter().any(|l| l.rel == "collection"));
    }

    #[test]
    fn test_collection_with_parameters() {
        use crate::parameters::Parameter;
        use std::collections::HashMap;

        let mut params = HashMap::new();
        params.insert("TMP".to_string(), Parameter::new("TMP", "Temperature"));

        let collection = Collection::new("test").with_parameters(params);

        assert!(collection.parameter_names.is_some());
        let params = collection.parameter_names.unwrap();
        assert!(params.contains_key("TMP"));
    }
}
