use std::{collections::HashMap, mem::MaybeUninit, slice};
use windows::Win32::System::Performance::*;
use windows::core::{Owned, PCWSTR};

pub(super) type Joined<'a, const N: usize> = HashMap<&'a [u16], ([Option<u64>; N], Option<u64>)>;

type Spec = (&'static str, PCWSTR);

pub(super) struct Query<const N: usize> {
    name: &'static str,
    handle: Option<Owned<PDH_HQUERY>>,
    counters: [Counter; N],
    optional: Option<Counter>,
}

struct Counter {
    spec: Spec,
    handle: PDH_HCOUNTER, // Owned by the query, including on early return.
    array: RawArray,
}

#[derive(Default)]
pub(super) struct QueryErrors {
    pub base: Option<String>,
    pub optional: Option<String>,
}

impl QueryErrors {
    fn record(&mut self, optional: bool, name: &str, message: String) {
        let target = if optional {
            &mut self.optional
        } else {
            &mut self.base
        };
        if let Some(text) = target {
            text.push_str("; ");
            text.push_str(&message);
        } else {
            *target = Some(format!("PDH {name}: {message}"));
        }
    }
}

impl Counter {
    fn new(spec: Spec) -> Self {
        Self {
            spec,
            handle: PDH_HCOUNTER::default(),
            array: RawArray::default(),
        }
    }
}

impl<const N: usize> Query<N> {
    pub(super) fn new(name: &'static str, specs: [Spec; N]) -> Self {
        Self {
            name,
            handle: None,
            counters: specs.map(Counter::new),
            optional: None,
        }
    }

    pub(super) fn set_optional(&mut self, spec: Option<Spec>) {
        if self.optional.is_some() != spec.is_some() {
            if let Some(old) = self.optional.take()
                && !old.handle.is_invalid()
            {
                unsafe { PdhRemoveCounter(old.handle) };
            }
            self.optional = spec.map(Counter::new);
        }
    }

    // Keep an optional counter's failure separate from the base inventory's status.
    pub(super) fn collect(&mut self) -> QueryErrors {
        let mut errors = QueryErrors::default();
        for c in self.counters.iter_mut().chain(&mut self.optional) {
            c.array.count = 0; // Never expose a previous tick as a new observation.
        }
        let query = match &self.handle {
            Some(handle) => **handle,
            None => {
                let mut handle = PDH_HQUERY::default();
                let status = unsafe { PdhOpenQueryW(None, 0, &mut handle) };
                if status != 0 {
                    errors.record(false, self.name, format!("PdhOpenQueryW (0x{status:08X})."));
                    return errors;
                }
                self.handle = Some(unsafe { Owned::new(handle) });
                handle
            }
        };

        for (i, c) in self
            .counters
            .iter_mut()
            .chain(&mut self.optional)
            .enumerate()
        {
            if c.handle.is_invalid() {
                let mut handle = PDH_HCOUNTER::default();
                let status = unsafe { PdhAddEnglishCounterW(query, c.spec.1, 0, &mut handle) };
                if status == 0 {
                    c.handle = handle;
                } else {
                    errors.record(
                        i == N,
                        self.name,
                        format!("{}: PdhAddEnglishCounterW (0x{status:08X})", c.spec.0),
                    );
                }
            }
        }
        if self
            .counters
            .iter()
            .chain(&self.optional)
            .all(|c| c.handle.is_invalid())
        {
            self.handle = None;
        } else {
            let status = unsafe { PdhCollectQueryData(query) };
            if status != 0 {
                self.handle = None;
                for c in self.counters.iter_mut().chain(&mut self.optional) {
                    c.handle = PDH_HCOUNTER::default();
                }
                errors.record(
                    false,
                    self.name,
                    format!("PdhCollectQueryData (0x{status:08X})"),
                );
            } else {
                for (i, c) in self
                    .counters
                    .iter_mut()
                    .chain(&mut self.optional)
                    .enumerate()
                {
                    if !c.handle.is_invalid()
                        && let Err(status) = c.array.read(c.handle)
                    {
                        errors.record(
                            i == N,
                            self.name,
                            format!("{}: PdhGetRawCounterArrayW (0x{status:08X})", c.spec.0),
                        );
                        unsafe { PdhRemoveCounter(c.handle) };
                        c.handle = PDH_HCOUNTER::default();
                    }
                }
            }
        }
        errors
    }

    pub(super) fn joined(&self) -> Joined<'_, N> {
        let mut rows = join(self.counters.each_ref().map(|c| c.array.items()));
        if let Some(extra) = &self.optional {
            for (name, value) in extra.array.items() {
                if let Some(row) = rows.get_mut(name) {
                    row.1 = value;
                }
            }
        }
        rows
    }
}

pub(super) fn join<'a, const N: usize>(
    columns: [impl IntoIterator<Item = (&'a [u16], Option<u64>)>; N],
) -> Joined<'a, N> {
    let mut rows = Joined::new();
    for (index, column) in columns.into_iter().enumerate() {
        let column = column.into_iter();
        if rows.is_empty() {
            let (minimum, maximum) = column.size_hint();
            rows.reserve(maximum.unwrap_or(minimum));
        }
        for (name, value) in column {
            rows.entry(name).or_insert(([None; N], None)).0[index] = value;
        }
    }
    rows
}

#[derive(Default)]
struct RawArray {
    // PDH stores an aligned array of records followed by their UTF-16 strings.
    storage: Vec<MaybeUninit<PDH_RAW_COUNTER_ITEM_W>>,
    count: usize,
}

impl RawArray {
    fn read(&mut self, handle: PDH_HCOUNTER) -> Result<(), u32> {
        self.count = 0;
        let item_size = size_of::<PDH_RAW_COUNTER_ITEM_W>();
        let mut count = 0;
        // Try the retained buffer first. A nonzero undersized buffer's returned
        // size is unspecified; only a fresh null-buffer probe can size the retry.
        let mut bytes = u32::try_from(size_of_val(self.storage.as_slice())).unwrap_or(u32::MAX);
        for attempt in 0..3 {
            if bytes == 0 {
                let status =
                    unsafe { PdhGetRawCounterArrayW(handle, &mut bytes, &mut count, None) };
                if status == 0 && bytes == 0 {
                    return Ok(());
                }
                if status != PDH_MORE_DATA {
                    return Err(if status == 0 {
                        PDH_INVALID_DATA
                    } else {
                        status
                    });
                }
                if bytes == 0 {
                    return Err(PDH_INVALID_DATA);
                }
                let words = (bytes as usize).div_ceil(item_size);
                if words > self.storage.len() {
                    self.storage
                        .try_reserve(words - self.storage.len())
                        .map_err(|_| PDH_MEMORY_ALLOCATION_FAILURE)?;
                    // Also use the allocator's growth headroom on later samples.
                    self.storage
                        .resize_with(self.storage.capacity(), MaybeUninit::uninit);
                }
                bytes = u32::try_from(size_of_val(self.storage.as_slice())).unwrap_or(u32::MAX);
            }
            let supplied = bytes;
            let status = unsafe {
                PdhGetRawCounterArrayW(
                    handle,
                    &mut bytes,
                    &mut count,
                    Some(self.storage.as_mut_ptr().cast()),
                )
            };
            if status == 0 {
                if count as usize > (bytes.min(supplied) as usize / item_size) {
                    return Err(PDH_INVALID_DATA);
                }
                self.count = count as usize;
                return Ok(());
            }
            if attempt == 2 || !matches!(status, PDH_MORE_DATA | PDH_INVALID_ARGUMENT) {
                return Err(status);
            }
            bytes = 0;
        }
        unreachable!()
    }

    fn items(&self) -> impl Iterator<Item = (&[u16], Option<u64>)> {
        // Only the prefix reported by a successful call consists of initialized
        // records. Their NUL-terminated names live in the same immutable buffer.
        let items: &[PDH_RAW_COUNTER_ITEM_W] =
            unsafe { slice::from_raw_parts(self.storage.as_ptr().cast(), self.count) };
        items.iter().filter_map(|item| {
            if item.szName.is_null() {
                return None;
            }
            let raw = &item.RawValue;
            let value = match raw.CStatus {
                PDH_CSTATUS_NEW_DATA | PDH_CSTATUS_VALID_DATA => u64::try_from(raw.FirstValue).ok(),
                _ => None,
            };
            Some((unsafe { item.szName.as_wide() }, value))
        })
    }
}
