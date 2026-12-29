//! The functions and calls of one package in a run, by the text of their code.

use std::collections::{BTreeMap, HashMap};

use sha2::{Digest as _, Sha256};

use super::format::{CALL_TEXT_MAX_CHARS, Call, Function};
use crate::analysis_api::TS_JS_MODULE_FUNCTION_NAME;
use crate::analysis_neutral::calls::facts::CallSiteFact;
use crate::analysis_neutral::ids::CallSiteId;
use crate::analysis_neutral::package_graph::{
    CallsiteIdentity, FileCallsiteSpec, FileFunctionSpec, FunctionIdentity,
    compute_file_callsite_identities, compute_file_function_identities,
};
use crate::core::{AnalysisDb, FileId, FunctionFact, FunctionId, Span};

pub(crate) struct FunctionAnchor {
    pub(crate) id: FunctionId,
    pub(crate) name: String,
    pub(crate) span: Span,
    identity: FunctionIdentity,
    copies: u32,
    /// The function this one is written in.
    parent: Option<usize>,
}

pub(crate) struct CallAnchor {
    pub(crate) id: CallSiteId,
    pub(crate) caller: usize,
    pub(crate) span: Span,
    text: String,
    identity: CallsiteIdentity,
    copies: u32,
}

/// The functions and calls of the chosen files of one package.
#[derive(Default)]
pub(crate) struct Anchors {
    pub(crate) functions: Vec<FunctionAnchor>,
    pub(crate) calls: Vec<CallAnchor>,
    /// File, name and text to the equal functions, in source order.
    by_name: HashMap<String, HashMap<String, HashMap<String, Vec<usize>>>>,
    /// Caller and text to the equal calls, in source order.
    by_text: HashMap<usize, HashMap<String, Vec<usize>>>,
}

impl Anchors {
    /// Indexes `files`, given with their paths inside the package. A file whose
    /// functions cannot be told apart is left out, so nothing in it matches.
    pub(crate) fn build(db: &AnalysisDb, files: &BTreeMap<FileId, String>) -> Self {
        let mut rows = BTreeMap::<FileId, (Vec<&FunctionFact>, Vec<&CallSiteFact>)>::new();
        for function in db.functions() {
            if files.contains_key(&function.file) {
                rows.entry(function.file).or_default().0.push(function);
            }
        }
        for site in db.call_sites() {
            if files.contains_key(&site.file) {
                rows.entry(site.file).or_default().1.push(site);
            }
        }
        let mut anchors = Self::default();
        for (file, (functions, sites)) in rows {
            let Some(source) = db.file(file).map(|file| &*file.source) else {
                continue;
            };
            if let Err(error) = anchors.add_file(&files[&file], source, &functions, &sites) {
                tracing::debug!(
                    target: "polint::corrections",
                    file = files[&file],
                    %error,
                    "cannot tell the functions or calls of a file apart"
                );
            }
        }
        anchors
    }

    fn add_file(
        &mut self,
        path: &str,
        source: &str,
        functions: &[&FunctionFact],
        sites: &[&CallSiteFact],
    ) -> anyhow::Result<()> {
        let ties = functions
            .iter()
            .map(|function| format!("{:?}", function.id))
            .collect::<Vec<_>>();
        let specs = functions
            .iter()
            .zip(&ties)
            .map(|(function, tie_breaker)| FileFunctionSpec {
                start: function.span.start_byte,
                end: function.span.end_byte,
                raw_name: &function.name,
                is_module: is_module(function),
                tie_breaker,
            })
            .collect::<Vec<_>>();
        let function_ids = compute_file_function_identities(path, source, &specs)?;

        let base = self.functions.len();
        let caller_of = functions
            .iter()
            .enumerate()
            .map(|(at, function)| (function.id, base + at))
            .collect::<HashMap<_, _>>();
        let sites = sites
            .iter()
            .filter_map(|site| Some((*site, *caller_of.get(&site.caller)?)))
            .collect::<Vec<_>>();
        let ties = sites
            .iter()
            .map(|(site, _)| format!("{:?}", site.id))
            .collect::<Vec<_>>();
        let specs = sites
            .iter()
            .zip(&ties)
            .map(|((site, caller), tie_breaker)| FileCallsiteSpec {
                caller: *caller as u32,
                start: site.span.start_byte,
                end: site.span.end_byte,
                tie_breaker,
            })
            .collect::<Vec<_>>();
        let site_ids = compute_file_callsite_identities(path, source, &specs)?;

        let parents = parents(functions);
        for ((function, identity), parent) in functions.iter().zip(function_ids).zip(parents) {
            self.functions.push(FunctionAnchor {
                id: function.id,
                name: function.name.clone(),
                span: function.span.clone(),
                identity,
                copies: 0,
                parent: parent.map(|parent| base + parent),
            });
        }
        let names = self.by_name.entry(path.to_string()).or_default();
        for at in base..self.functions.len() {
            let identity = &self.functions[at].identity;
            names
                .entry(identity.name.clone())
                .or_default()
                .entry(identity.body.clone())
                .or_default()
                .push(at);
        }
        for equal in names.values_mut().flat_map(HashMap::values_mut) {
            equal.sort_by_key(|at| self.functions[*at].identity.ordinal);
            for at in &*equal {
                self.functions[*at].copies = equal.len() as u32;
            }
        }

        let base = self.calls.len();
        for ((site, caller), identity) in sites.into_iter().zip(site_ids) {
            let text = &source[site.span.start_byte as usize..site.span.end_byte as usize];
            self.by_text
                .entry(caller)
                .or_default()
                .entry(identity.text.clone())
                .or_default()
                .push(self.calls.len());
            self.calls.push(CallAnchor {
                id: site.id,
                caller,
                span: site.span.clone(),
                text: text.chars().take(CALL_TEXT_MAX_CHARS).collect(),
                identity,
                copies: 0,
            });
        }
        let callers = self.calls[base..]
            .iter()
            .map(|call| call.caller)
            .collect::<std::collections::BTreeSet<_>>();
        for caller in callers {
            for equal in self.by_text.entry(caller).or_default().values_mut() {
                equal.sort_by_key(|at| self.calls[*at].identity.ordinal);
                for at in &*equal {
                    self.calls[*at].copies = equal.len() as u32;
                }
            }
        }
        Ok(())
    }

    /// The function a file names, or why it is not there.
    pub(crate) fn function(&self, wanted: &Function) -> Result<usize, &'static str> {
        let equal = self
            .by_name
            .get(&wanted.file)
            .and_then(|names| names.get(&wanted.function))
            .ok_or("function not found")?
            .get(&wanted.sha256)
            .ok_or("function changed")?;
        copy_of(equal, wanted.copy, wanted.of).ok_or("number of copies changed")
    }

    /// The call a file names, or why it is not there.
    pub(crate) fn call(&self, wanted: &Call) -> Result<usize, &'static str> {
        let caller = self.function(&wanted.within)?;
        let equal = self
            .by_text
            .get(&caller)
            .and_then(|texts| texts.get(&wanted.sha256))
            .ok_or("call not found")?;
        copy_of(equal, wanted.copy, wanted.of).ok_or("number of copies changed")
    }

    /// Hashes the own text of every function around a call: of its caller, of
    /// what that is written in, and so on up to the top level of the file.
    pub(crate) fn around(&self, call: usize) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"polint-around-v1\0");
        let mut next = Some(self.calls[call].caller);
        while let Some(at) = next {
            let function = &self.functions[at];
            hasher.update(function.identity.body.as_bytes());
            next = function.parent;
        }
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub(crate) fn describe_function(&self, at: usize) -> Function {
        let function = &self.functions[at];
        Function {
            file: function.identity.path.clone(),
            function: function.identity.name.clone(),
            sha256: function.identity.body.clone(),
            copy: function.identity.ordinal + 1,
            of: function.copies,
            line: function.span.start_line,
        }
    }

    pub(crate) fn describe_call(&self, at: usize) -> Call {
        let call = &self.calls[at];
        Call {
            within: self.describe_function(call.caller),
            text: call.text.clone(),
            sha256: call.identity.text.clone(),
            around: self.around(at),
            copy: call.identity.ordinal + 1,
            of: call.copies,
            line: call.span.start_line,
        }
    }

    pub(crate) fn path(&self, function: usize) -> &str {
        &self.functions[function].identity.path
    }
}

fn is_module(function: &FunctionFact) -> bool {
    function.name == TS_JS_MODULE_FUNCTION_NAME
}

/// The copy a file names, if the number of copies is still the same.
fn copy_of(equal: &[usize], copy: u32, of: u32) -> Option<usize> {
    if equal.len() != of as usize {
        return None;
    }
    equal.get((copy as usize).checked_sub(1)?).copied()
}

/// For each function the innermost one it is written in. The top level of a
/// file holds every function of it, also one that spans the whole file.
fn parents(functions: &[&FunctionFact]) -> Vec<Option<usize>> {
    let mut order = (0..functions.len()).collect::<Vec<_>>();
    order.sort_by_key(|at| {
        let function = functions[*at];
        (
            function.span.start_byte,
            std::cmp::Reverse(function.span.end_byte),
            !is_module(function),
        )
    });
    let holds = |outer: usize, inner: usize| {
        let (outer, inner) = (functions[outer], functions[inner]);
        let equal = outer.span.start_byte == inner.span.start_byte
            && outer.span.end_byte == inner.span.end_byte;
        inner.span.end_byte <= outer.span.end_byte
            && (!equal || (is_module(outer) && !is_module(inner)))
    };
    let mut parents = vec![None; functions.len()];
    let mut open = Vec::<usize>::new();
    for at in order {
        while open.last().is_some_and(|outer| !holds(*outer, at)) {
            open.pop();
        }
        parents[at] = open.last().copied();
        open.push(at);
    }
    parents
}
