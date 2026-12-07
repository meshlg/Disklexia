use std::borrow::Cow;

use crate::types::{Notice, ProcessStatus};
use windows::Win32::Globalization::GetUserDefaultUILanguage;

// Keep format strings literal so Rust checks both translations and their arguments.
macro_rules! catalog {
    ($name:ident; $($key:ident: $value:tt,)+) => {
        macro_rules! $name { $(($key) => { $value };)+ }
        pub(crate) use $name;
    };
}
mod en;
mod ru;
pub(crate) use en::english;
pub(crate) use ru::russian;

macro_rules! tr {
    ($lang:expr, $key:ident) => {
        match $lang {
            $crate::i18n::Language::English => $crate::i18n::english!($key),
            $crate::i18n::Language::Russian => $crate::i18n::russian!($key),
        }
    };
    ($lang:expr, $key:ident, $($args:tt)+) => {
        match $lang {
            $crate::i18n::Language::English => format!($crate::i18n::english!($key), $($args)+),
            $crate::i18n::Language::Russian => format!($crate::i18n::russian!($key), $($args)+),
        }
    };
}
pub(crate) use tr;

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) enum Language {
    #[default]
    English,
    Russian,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum LanguageChoice {
    System,
    Russian,
    English,
}

impl LanguageChoice {
    pub(crate) const ALL: [Self; 3] = [Self::System, Self::Russian, Self::English];

    pub(crate) fn resolve(self, system: Language) -> Language {
        match self {
            Self::System => system,
            Self::Russian => Language::Russian,
            Self::English => Language::English,
        }
    }

    pub(crate) fn label(self, lang: Language) -> &'static str {
        match self {
            Self::System => tr!(lang, system_default),
            Self::Russian => russian!(native_name),
            Self::English => english!(native_name),
        }
    }
}

impl Language {
    pub(crate) fn system() -> Self {
        Self::from_windows_id(unsafe { GetUserDefaultUILanguage() })
    }

    fn from_windows_id(id: u16) -> Self {
        // The low ten bits of a LANGID identify the primary language, not its region.
        if id & 0x03ff == 0x19 {
            Self::Russian
        } else {
            Self::English
        }
    }

    pub(crate) fn windows_id(self) -> u16 {
        match self {
            Self::English => 0x0409,
            Self::Russian => 0x0419,
        }
    }

    pub(crate) fn decimal(self, value: f64, precision: usize) -> String {
        let text = format!("{value:.precision$}");
        match self {
            Self::English => text,
            Self::Russian => text.replace('.', ","),
        }
    }

    pub(crate) fn process_status(self, status: ProcessStatus) -> &'static str {
        match status {
            ProcessStatus::Ended => tr!(self, ended),
            ProcessStatus::NoSample => tr!(self, no_sample),
            ProcessStatus::System => tr!(self, system_process),
            ProcessStatus::Observed => tr!(self, observed),
        }
    }

    pub(crate) fn notice(self, notice: &Notice) -> Cow<'_, str> {
        match notice {
            Notice::Pdh(message) => message.as_str().into(),
            Notice::NetworkQuery(e) => tr!(self, network_query, e).into(),
            Notice::ServicesUnavailable(e) => tr!(self, services_unavailable, e).into(),
            Notice::NoInterfaceTable => tr!(self, no_interface_table).into(),
            Notice::NoPhysicalAdapters => tr!(self, no_adapters).into(),
            Notice::NetworkOverflow => tr!(self, network_overflow).into(),
            Notice::DiskReadWriteIncomplete => tr!(self, incomplete_disk).into(),
            Notice::NoDiskInstances => tr!(self, no_disks).into(),
            Notice::MissingDiskNumber => tr!(self, missing_disk_number).into(),
            Notice::DuplicateDiskNumber => tr!(self, duplicate_disk_number).into(),
            Notice::DiskHistoryRestarted => tr!(self, disk_restarted).into(),
            Notice::ProcessSamplesIncomplete => tr!(self, incomplete_process).into(),
            Notice::InvalidProcessId => tr!(self, invalid_pid).into(),
            Notice::NoProcessSamples => tr!(self, no_process_samples).into(),
            Notice::ProcessHistoryTrimmed => tr!(self, trimmed).into(),
            Notice::MissingParentPid => tr!(self, missing_parent).into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_uses_the_ui_language_and_manual_choices_override_it() {
        for id in [0x0419, 0x0819] {
            assert_eq!(
                LanguageChoice::System.resolve(Language::from_windows_id(id)),
                Language::Russian
            );
        }
        for id in [0x0409, 0x0809, 0x040c, 0] {
            assert_eq!(
                LanguageChoice::System.resolve(Language::from_windows_id(id)),
                Language::English
            );
        }
        assert_eq!(
            LanguageChoice::Russian.resolve(Language::English),
            Language::Russian
        );
        assert_eq!(
            LanguageChoice::English.resolve(Language::Russian),
            Language::English
        );
    }
}
