use clap::Args;
use common::{
    Error, instanceservice::ServiceInstance, instancesystem::SystemInstance, instancetenant::TenantInstance,
    jukebox::JukeBox,
};
use k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::{
    CustomResourceDefinition, ValidationRule,
};
use kube::CustomResourceExt;

#[derive(Args, Debug)]
pub struct Parameters {}

/// Rend `spec.category` et `spec.package` immuables sur un CRD d'instance (#276) :
/// une règle CEL `self == oldSelf` rejette toute modification en place — changer de
/// paquet sur place installerait un autre paquet sur les données du précédent.
/// `spec.jukebox` reste modifiable (changement de source). La chaîne est traitée
/// comme conditionnelle partout : un maillon absent saute le patch en silence, comme
/// les autres patchs de ce fichier. Le document `JukeBox` n'est pas concerné.
fn patch_instance_immutability(crd: &mut CustomResourceDefinition) {
    if let Some(v0) = crd.spec.versions.first_mut()
        && let Some(schema) = v0.schema.as_mut()
        && let Some(api) = schema.open_api_v3_schema.as_mut()
        && let Some(props) = api.properties.as_mut()
        && let Some(spec_props) = props.get_mut("spec").and_then(|spec| spec.properties.as_mut())
    {
        for field in ["category", "package"] {
            if let Some(node) = spec_props.get_mut(field) {
                node.x_kubernetes_validations = Some(vec![ValidationRule {
                    rule: "self == oldSelf".to_string(),
                    message: Some(format!(
                        "spec.{field} is immutable: delete the instance and create a new one"
                    )),
                    ..ValidationRule::default()
                }]);
            }
        }
    }
}

pub fn run(_args: &Parameters) -> std::result::Result<(), Error> {
    println!("---");
    let mut crd = JukeBox::crd();
    if let Some(ref mut v0) = crd.spec.versions.first_mut()
        && let Some(ref mut schema) = v0.schema
        && let Some(ref mut api) = schema.open_api_v3_schema
        && let Some(ref mut props) = api.properties
    {
        props.entry("status".into()).and_modify(|status| {
                    if let Some(ref mut props) = status.properties {
                        props.entry("packages".into()).and_modify(|pspec| {
                            if let Some(ref mut pprops) = pspec.items {
                                match pprops {
                                    k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::JSONSchemaPropsOrArray::Schema(sc) => {
                                        if let Some(ref mut pr) = sc.properties {
                                            pr.entry("options".into()).and_modify(|spec| {
                                                spec.x_kubernetes_preserve_unknown_fields = Some(true);
                                                spec.additional_properties = None;
                                            });
                                        }
                                    },k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::JSONSchemaPropsOrArray::Schemas(_x) => {}

                                }
                            }
                        });
                    }
                });
        props.entry("spec".into()).and_modify(|spec| {
            if let Some(ref mut props) = spec.properties {
                // schemars génère anyOf:[{oneOf:[...]}, {enum:[null],nullable:true}] pour Option<Enum>
                // On aplatit en oneOf direct + nullable:true sur le champ
                props.entry("source".into()).and_modify(|source| {
                    let one_of = source
                        .any_of
                        .as_ref()
                        .and_then(|any_of| any_of.first())
                        .and_then(|first| first.one_of.clone());
                    source.one_of = one_of;
                    source.any_of = None;
                    source.nullable = Some(true);
                });
            }
        });
    }
    print!("{}", common::yamlhandler::yaml_serialize_to_string(&crd)?);
    println!("---");
    let mut crd = TenantInstance::crd();
    if let Some(ref mut v0) = crd.spec.versions.first_mut()
        && let Some(ref mut schema) = v0.schema
        && let Some(ref mut api) = schema.open_api_v3_schema
        && let Some(ref mut props) = api.properties
    {
        props.entry("spec".into()).and_modify(|spec| {
            if let Some(ref mut props) = spec.properties {
                props.entry("options".into()).and_modify(|spec| {
                    spec.x_kubernetes_preserve_unknown_fields = Some(true);
                    spec.additional_properties = None;
                    //print!("{:?}", spec.additional_properties);
                });
            }
        });
    }
    patch_instance_immutability(&mut crd);
    print!("{}", common::yamlhandler::yaml_serialize_to_string(&crd)?);
    println!("---");
    let mut crd = ServiceInstance::crd();
    if let Some(ref mut v0) = crd.spec.versions.first_mut()
        && let Some(ref mut schema) = v0.schema
        && let Some(ref mut api) = schema.open_api_v3_schema
        && let Some(ref mut props) = api.properties
    {
        props.entry("spec".into()).and_modify(|spec| {
            if let Some(ref mut props) = spec.properties {
                props.entry("options".into()).and_modify(|spec| {
                    spec.x_kubernetes_preserve_unknown_fields = Some(true);
                    spec.additional_properties = None;
                    //print!("{:?}", spec.additional_properties);
                });
            }
        });
    }
    patch_instance_immutability(&mut crd);
    print!("{}", common::yamlhandler::yaml_serialize_to_string(&crd)?);
    println!("---");
    let mut crd = SystemInstance::crd();
    if let Some(ref mut v0) = crd.spec.versions.first_mut()
        && let Some(ref mut schema) = v0.schema
        && let Some(ref mut api) = schema.open_api_v3_schema
        && let Some(ref mut props) = api.properties
    {
        props.entry("spec".into()).and_modify(|spec| {
            if let Some(ref mut props) = spec.properties {
                props.entry("options".into()).and_modify(|spec| {
                    spec.x_kubernetes_preserve_unknown_fields = Some(true);
                    spec.additional_properties = None;
                    //print!("{:?}", spec.additional_properties);
                });
            }
        });
    }
    patch_instance_immutability(&mut crd);
    print!("{}", common::yamlhandler::yaml_serialize_to_string(&crd)?);
    Ok(())
}
