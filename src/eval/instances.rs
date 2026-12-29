//! `filterIsInstance`, which asks whether a value is an instance of a class
//! that is itself a value.

use super::*;

/// The class argument of a method declared to take a `Class`.
pub(super) fn class_arg(args: &[Value]) -> Result<&Arc<ObjectSource>> {
    let [class] = args else {
        return Err(Error::Eval(format!(
            "Expected 1 function argument but got {}.",
            args.len()
        )));
    };
    match class {
        Value::Object(_, Some(source)) if source.kind == ObjectKind::Class => Ok(source),
        Value::Null => Err(Error::Eval(
            "Expected value of type `Class`, but got `null`.".into(),
        )),
        Value::Object(_, Some(source))
            if source.type_identity.as_deref() == Some("pkl:base#TypeAlias") =>
        {
            Err(stdlib::error_with_values(
                "Expected value of type `Class`, but got type `TypeAlias`.",
                &[("Value", class)],
            ))
        }
        other => Err(stdlib::error_with_values(
            format!(
                "Expected value of type `Class`, but got type `{}`.",
                pkl_class_name(other)
            ),
            &[("Value", other)],
        )),
    }
}

/// The name of the `pkl:base` class with this identity. A class `new` builds
/// from a template is identified as a module's class is.
pub(super) fn base_class_name(identity: &str) -> Option<&str> {
    let name = identity.strip_prefix("pkl:base")?;
    name.strip_prefix(['#', '.'])
}

impl Evaluator {
    /// Whether the class of `value` is `class` or a subclass of it.
    pub(super) fn is_instance_of(&self, value: &Value, class: &ObjectSource) -> bool {
        let Some(wanted) = class.type_identity.as_deref() else {
            return false;
        };
        // A `Map` keeps no class.
        if matches!(value, Value::Object(_, None)) {
            return base_class_name(wanted)
                .is_some_and(|wanted| reflect_base::is_base_subclass("Map", wanted));
        }
        let Ok(Value::Object(_, Some(own))) = stdlib::get_class(value) else {
            return false;
        };
        let Some(identity) = own.type_identity.as_deref() else {
            return false;
        };
        let inherited = match value {
            Value::Object(_, Some(source)) if source.kind != ObjectKind::Class => {
                source.parent_type_identities.as_slice()
            }
            _ => &[],
        };
        if identity == wanted || inherited.iter().any(|parent| parent == wanted) {
            return true;
        }
        let Some(wanted) = base_class_name(wanted) else {
            return false;
        };
        // The standard library class at the end of the superclasses that the
        // value's class records.
        let oldest = inherited.last().map_or(identity, String::as_str);
        let base = if stdlib::module_class_name(oldest).is_some() {
            "Module"
        } else {
            base_class_name(oldest).unwrap_or_else(|| self.declared_base_class(oldest))
        };
        reflect_base::is_base_subclass(base, wanted)
    }

    /// The class of `pkl:base` that the class a module declares, with this
    /// identity, extends.
    fn declared_base_class(&self, identity: &str) -> &'static str {
        let parent = identity.rsplit_once('.').and_then(|(namespace, name)| {
            self.module_declarations
                .get(namespace)?
                .iter()
                .filter(|declared| declared.is_class && *declared.name == *name)
                .min_by_key(|declared| declared.nested)?
                .parent
                .as_deref()
        });
        let parent = parent.map(|parent| parent.rsplit('.').next().unwrap_or(parent));
        parent.and_then(reflect_base::base_class).unwrap_or("Typed")
    }
}
