//! Windows' own progress window. It appears only when something takes a moment.

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx,
};
use windows::Win32::UI::Shell::{IProgressDialog, PROGDLG_AUTOTIME, PROGDLG_NOPROGRESSBAR};
use windows_core::{GUID, HSTRING, w};

const CLSID_PROGRESS_DIALOG: GUID = GUID::from_u128(0xf8383852_fcd3_11d1_a6b9_006097df5bd4);

pub struct Progress(Option<IProgressDialog>);

impl Progress {
    /// `measured` shows a bar, for work whose size is known.
    pub fn start(title: &str, measured: bool) -> Self {
        let make = || -> windows_core::Result<IProgressDialog> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
                let dialog: IProgressDialog =
                    CoCreateInstance(&CLSID_PROGRESS_DIALOG, None, CLSCTX_INPROC_SERVER)?;
                dialog.SetTitle(w!("SSH folder"))?;
                dialog.SetLine(1, &HSTRING::from(title), true, None)?;
                let bar = if measured { 0 } else { PROGDLG_NOPROGRESSBAR };
                dialog.StartProgressDialog(None, None, PROGDLG_AUTOTIME | bar, None)?;
                Ok(dialog)
            }
        };
        Progress(make().ok())
    }

    pub fn show(&self, text: &str) {
        if let Some(dialog) = &self.0 {
            let _ = unsafe { dialog.SetLine(2, &HSTRING::from(text), true, None) };
        }
    }

    pub fn advance(&self, done: u64, total: u64) {
        if let Some(dialog) = &self.0 {
            let _ = unsafe { dialog.SetProgress64(done, total) };
        }
    }

    pub fn cancelled(&self) -> bool {
        self.0.as_ref().is_some_and(|dialog| unsafe { dialog.HasUserCancelled() }.as_bool())
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if let Some(dialog) = &self.0 {
            let _ = unsafe { dialog.StopProgressDialog() };
        }
    }
}
