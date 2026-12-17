//! L9 唯一工具注册表：判别分支白名单校验、参数错误纠偏提示、
//! instant 施工模式越权守卫、FastMCP 顶层参数模型校验。

use super::pyval::{brief_errors, catalog, format_allowed_keys, format_validation_error, validate_model, Fail, ModelErr, TypeDesc, ValErr, VariantDesc};
use crate::core::utils::{py_repr, py_str_repr, Json, Map};
use serde_json::{json, Value};

/// 解析分支并校验负载（VariantSchemaSpec.validate_payload），成功返回 {"variant": 名, "payload": 字典}。
pub fn validate_variant(vd: &VariantDesc, outer: &Map) -> Result<Json, ModelErr> {
    let tool = &vd.tool_name;
    let pf = &vd.payload_field;
    let Some(Value::Object(raw0)) = outer.get(pf) else {
        return Err(ModelErr::Command(format!("{} 的 {} 必须是对象字典", tool, pf)));
    };
    let mut raw = raw0.clone();
    let (vname, vlabel) = if let Some(d) = &vd.discriminator {
        let v = outer.get(d).map(|x| if let Value::String(s) = x { s.clone() } else { py_repr(x) }).unwrap_or_default();
        let label = format!("{}={}", d, py_str_repr(&v));
        (v, label)
    } else if let Some(pd) = &vd.payload_discriminator {
        let vname = match raw.get(pd) {
            None | Some(Value::Null) => {
                let vn = vd.default_variant.clone().unwrap_or_default();
                if raw.contains_key(pd) {
                    raw.insert(pd.clone(), json!(vn));
                }
                vn
            }
            Some(Value::String(s)) => {
                let t = s.trim().to_string();
                if &t != s {
                    raw.insert(pd.clone(), json!(t));
                }
                t
            }
            Some(other) => py_repr(other),
        };
        let label = format!("{}.{}={}", pf, pd, py_str_repr(&vname));
        (vname, label)
    } else {
        return Err(ModelErr::Command(format!("{} 的 VariantSchemaSpec 未配置 discriminator", tool)));
    };
    let Some(sub) = vd.variants.get(&vname) else {
        return Err(ModelErr::Command(format!("{} 无效的分支 {}（可选：{}）", tool, vlabel, vd.variants.keys().cloned().collect::<Vec<_>>().join(", "))));
    };
    let payload = validate_variant_payload(tool, &vlabel, pf, sub, &raw)?;
    Ok(json!({"variant": vname, "payload": payload}))
}

/// 用分支子模型严格校验负载：未知键 / 缺必填给出精确合法键清单。
pub fn validate_variant_payload(tool: &str, vlabel: &str, pf: &str, sub: &str, raw: &Map) -> Result<Json, ModelErr> {
    let m = &catalog().models[sub];
    let allowed = format_allowed_keys(sub);
    let names: Vec<&str> = m.fields.iter().map(|f| f.name.as_str()).collect();
    let unknown: Vec<&String> = raw.keys().filter(|k| !names.contains(&k.as_str())).collect();
    let required: Vec<&str> = m.fields.iter().filter(|f| f.required).map(|f| f.name.as_str()).collect();
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|k| match raw.get(*k) {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s.trim().is_empty(),
            _ => false,
        })
        .collect();
    let jn = |v: &[&str]| v.join(", ");
    let unknown_s: Vec<&str> = unknown.iter().map(|s| s.as_str()).collect();
    if !unknown.is_empty() && !missing.is_empty() {
        return Err(ModelErr::Command(format!("{}({}) {} 包含未知键：{}，且缺少必填 {} 字段：{}；允许的键：{}", tool, vlabel, pf, jn(&unknown_s), pf, jn(&missing), allowed)));
    }
    if !unknown.is_empty() {
        if m.fields.is_empty() {
            return Err(ModelErr::Command(format!("{}({}) {} 不接受任何字段，收到未知键：{}；允许的键：{}", tool, vlabel, pf, jn(&unknown_s), allowed)));
        }
        return Err(ModelErr::Command(format!("{}({}) {} 包含未知键：{}；允许的键：{}", tool, vlabel, pf, jn(&unknown_s), allowed)));
    }
    if !missing.is_empty() {
        return Err(ModelErr::Command(format!("{}({}) 缺少必填 {} 字段：{}（必填：{}；允许的键：{}）", tool, vlabel, pf, jn(&missing), jn(&required), allowed)));
    }
    match validate_model(sub, &Value::Object(raw.clone())) {
        Ok(m) => Ok(Value::Object(m)),
        Err(Fail::Command(s)) => Err(ModelErr::Command(s)),
        Err(Fail::Invalid(errs)) => {
            let e = brief_errors(&errs, pf, 5);
            Err(ModelErr::Command(format!("{}({}) {} 参数校验失败：{}；允许的键：{}", tool, vlabel, pf, e.join("; "), allowed)))
        }
    }
}

/// 解析后的工具参数：顶层字段 + （分支工具）分支名与子模型负载。
#[derive(Debug, Clone)]
pub struct Parsed {
    pub args: Map,
    pub payload: Map,
}

impl Parsed {
    pub fn get(&self, k: &str) -> &Json {
        self.args.get(k).unwrap_or(&Value::Null)
    }
    pub fn p(&self, k: &str) -> &Json {
        self.payload.get(k).unwrap_or(&Value::Null)
    }
}

/// 只读/预览类工具允许带 build_mode="instant"。
pub const MODE_PREVIEW_TOOLS: [&str; 3] = ["world_observe", "world_events", "chat_player"];

fn find_instant(node: &Json) -> bool {
    match node {
        Value::Object(m) => m.iter().any(|(k, v)| (k == "build_mode" && v.as_str().map(|s| s.trim().to_lowercase() == "instant").unwrap_or(false)) || find_instant(v)),
        Value::Array(a) => a.iter().any(find_instant),
        _ => false,
    }
}

/// 大模型/MCP 不得单次把施工模式改成 instant，除非玩家已把全局施工模式设为 instant。
pub fn guard_instant_override(perception: &crate::perception::PerceptionEngine, name: &str, arguments: &Json) -> Result<(), String> {
    if MODE_PREVIEW_TOOLS.contains(&name) || !find_instant(arguments) { return Ok(()); }
    let cfg_mode = perception.build_policy().0.as_str();
    if cfg_mode == "instant" { return Ok(()); }
    Err(format!(
        "工具 {} 被拒绝：当前施工模式是 {}，不允许单次改用 instant（不扣材料直接生成建筑，等于作弊）。请去掉 build_mode 用默认模式施工；确实需要 instant 只能由玩家把全局施工模式改成 instant。",
        name, cfg_mode
    ))
}

/// ToolRegistry.dispatch 的校验部分：返回解析后的参数，或 CommandError 文本。
pub fn parse_tool_args(name: &str, arguments: &Json) -> Result<Parsed, String> {
    let cat = catalog();
    let Some(t) = cat.tools.iter().find(|t| t.name == name) else {
        return Err(format!("未知工具：{}。可用工具：{}", name, cat.tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>().join(", ")));
    };
    let m = &cat.models[&t.model];
    let mut raw = Map::new();
    if let Value::Object(a) = arguments {
        for (k, v) in a {
            let factory = m.fields.iter().find(|f| &f.name == k).map(|f| f.has_factory).unwrap_or(false);
            if v.is_null() && factory {
                continue;
            }
            raw.insert(k.clone(), v.clone());
        }
    }
    match validate_model(&t.model, &Value::Object(raw)) {
        Ok(mut args) => {
            let payload = args.remove("__payload__").and_then(|mut p| p["payload"].as_object_mut().map(std::mem::take)).unwrap_or_default();
            Ok(Parsed { args, payload })
        }
        Err(Fail::Command(s)) => Err(s),
        Err(Fail::Invalid(errs)) => {
            let head: Vec<&ValErr> = errs.iter().take(5).collect();
            let e = brief_errors(&errs, "", 5);
            let mut hint = String::new();
            if head.iter().any(|e| e.typ == "extra_forbidden") {
                hint = format!("；允许的顶层键：{}", m.fields.iter().map(|f| f.name.clone()).collect::<Vec<_>>().join(", "));
                if let Some(vd) = &m.variant {
                    hint.push_str(&format!("（分支业务参数请放入 {} 对象内）", vd.payload_field));
                }
            }
            Err(format!("工具 {} 参数校验失败：{}{}", name, e.join("; "), hint))
        }
    }
}

fn is_str_like(t: &TypeDesc) -> bool {
    match t {
        TypeDesc::Str => true,
        TypeDesc::Literal { values } => values.iter().all(|v| v.is_string()),
        TypeDesc::Union { of } => of.iter().filter(|x| !matches!(x, TypeDesc::None)).all(is_str_like) && of.iter().any(|x| !matches!(x, TypeDesc::None)),
        _ => false,
    }
}

/// FastMCP 自动生成的顶层参数模型（extra=forbid、无自定义校验器、default_factory 字段变成 Optional 默认 None）：
/// 成功返回传给工具函数的完整参数（含默认值，再去掉 default_factory 字段的 None），失败返回 MCP 错误文本。
pub fn mcp_arg_model(name: &str, arguments: &Json) -> Result<Json, String> {
    let cat = catalog();
    let t = cat.tools.iter().find(|t| t.name == name).ok_or_else(|| format!("Unknown tool: {}", name))?;
    let m = &cat.models[&t.model];
    let input = arguments.as_object().cloned().unwrap_or_default();
    let mut out = Map::new();
    let mut errs: Vec<ValErr> = Vec::new();
    for f in &m.fields {
        match input.get(&f.name) {
            Some(v0) => {
                // pre_parse_json：非字符串字段收到 JSON 字符串时先解析
                let mut v = v0.clone();
                if let Value::String(s) = v0 {
                    if !is_str_like(&f.ty) {
                        if let Ok(p) = serde_json::from_str::<Json>(s) {
                            if !p.is_string() {
                                v = p;
                            }
                        }
                    }
                }
                if f.has_factory && v.is_null() {
                    out.insert(f.name.clone(), Value::Null);
                    continue;
                }
                match super::pyval::validate_field_type(&f.ty, &v, &[json!(f.name)]) {
                    Ok(x) => {
                        out.insert(f.name.clone(), x);
                    }
                    Err(Fail::Invalid(e)) => errs.extend(e),
                    Err(Fail::Command(message)) => return Err(message),
                }
            }
            None => {
                if f.required {
                    errs.push(ValErr { loc: vec![json!(f.name)], msg: "Field required".into(), typ: "missing".into(), input: Value::Object(input.clone()) });
                } else if f.has_factory {
                    out.insert(f.name.clone(), Value::Null);
                } else {
                    out.insert(f.name.clone(), f.default.clone());
                }
            }
        }
    }
    for (k, v) in &input {
        if !m.fields.iter().any(|f| &f.name == k) {
            errs.push(ValErr { loc: vec![json!(k)], msg: "Extra inputs are not permitted".into(), typ: "extra_forbidden".into(), input: v.clone() });
        }
    }
    if !errs.is_empty() {
        return Err(format!("Error executing tool {}: {}", name, format_validation_error(&format!("{}Arguments", name), &errs)));
    }
    let cleaned: Map = out.into_iter().filter(|(k, v)| !(v.is_null() && m.fields.iter().any(|f| &f.name == k && f.has_factory))).collect();
    Ok(Value::Object(cleaned))
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_variant_model_resolves_and_evolve_factory_variants_validate() {
        let cat = super::catalog();
        for (name, model) in &cat.models {
            let Some(vd) = &model.variant else { continue };
            for (variant, sub) in &vd.variants {
                assert!(
                    cat.models.contains_key(sub),
                    "{name} variant {variant} references missing model {sub}"
                );
            }
        }
        for (action, spec) in [
            ("add_gas_sink", "EvolveModuleRetrofitSpec"),
            ("add_gas_lane", "EvolveAddGasLaneSpec"),
            ("add_meters", "EvolveModuleRetrofitSpec"),
            ("electrify_smelting", "EvolveModuleRetrofitSpec"),
        ] {
            let raw = serde_json::Map::new();
            let ok = super::validate_variant_payload(
                "evolve_factory",
                &format!("action={action:?}"),
                "spec",
                spec,
                &raw,
            );
            if let Err(err) = ok {
                let msg = match err {
                    super::ModelErr::Command(msg) | super::ModelErr::Value(msg) => msg,
                };
                panic!("evolve_factory(action={action:?}) rejected empty spec: {msg}");
            }
        }
    }
}
