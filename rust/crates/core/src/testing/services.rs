use super::Answers;
use crate::{Events, Lease, PlatformService, Result, Task};
use farscreen_model::{Command, VirtualDisplayInfo};
use std::cell::{Cell, RefCell};
use std::future::ready;
use std::path::PathBuf;
use std::rc::{Rc, Weak};

/// Changes nothing on this computer.
pub struct FakePlatform {
    me: Weak<Self>,
    pub display: RefCell<VirtualDisplayInfo>,
    pub display_answers: Answers,
    pub inputs: RefCell<Vec<Command>>,
    pub urls: RefCell<Vec<String>>,
    pub reachable: Cell<bool>,
    /// Whether each power request held now keeps the screen on.
    pub awake: Rc<RefCell<Vec<bool>>>,
    pub login_item: Cell<Option<bool>>,
    /// What the user picks in the file dialog.
    pub picked: RefCell<Vec<PathBuf>>,
    events: Events<VirtualDisplayInfo>,
}

impl FakePlatform {
    pub fn new() -> Rc<Self> {
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            display: RefCell::new(VirtualDisplayInfo {
                driver_installed: true,
                driver_name: Some("Fake Display".into()),
                controllable: true,
                active: false,
                hint: None,
            }),
            display_answers: Answers::default(),
            inputs: RefCell::default(),
            urls: RefCell::default(),
            reachable: Cell::new(true),
            awake: Rc::default(),
            login_item: Cell::new(Some(false)),
            picked: RefCell::default(),
            events: Events::new(),
        })
    }
}

impl PlatformService for FakePlatform {
    fn virtual_display(&self) -> VirtualDisplayInfo {
        self.display.borrow().clone()
    }
    fn refresh_virtual_display(&self) -> Task<VirtualDisplayInfo> {
        Box::pin(ready(self.virtual_display()))
    }
    fn set_virtual_display(&self, enabled: bool) -> Task<Result<VirtualDisplayInfo>> {
        let me = self.me.upgrade().expect("it is being used");
        Box::pin(async move {
            me.display_answers.next().await?;
            me.display.borrow_mut().active = enabled;
            let display = me.virtual_display();
            me.events.emit(display.clone());
            Ok(display)
        })
    }
    fn is_virtual_monitor_name(&self, name: &str) -> bool {
        name == "Fake Display"
    }
    fn open_system_cast(&self) -> Task<Result<()>> {
        self.open_url("ms-settings:cast")
    }
    fn input(&self, command: &Command) {
        self.inputs.borrow_mut().push(command.clone());
    }
    fn check_inbound_reachable(&self, _port: u16) -> Task<bool> {
        Box::pin(ready(self.reachable.get()))
    }
    fn keep_awake(&self, display: bool) -> Lease {
        self.awake.borrow_mut().push(display);
        let awake = self.awake.clone();
        Lease::new(move || {
            let mut awake = awake.borrow_mut();
            if let Some(at) = awake.iter().position(|held| *held == display) {
                awake.remove(at);
            }
        })
    }
    fn login_item(&self) -> Option<bool> {
        self.login_item.get()
    }
    fn set_login_item(&self, on: bool) -> Result<()> {
        self.login_item.set(Some(on));
        Ok(())
    }
    /// Only written down in `urls`.
    fn open_url(&self, url: &str) -> Task<Result<()>> {
        self.urls.borrow_mut().push(url.to_owned());
        Box::pin(ready(Ok(())))
    }
    fn pick_media(&self, _owner: Option<isize>) -> Task<Result<Vec<PathBuf>>> {
        Box::pin(ready(Ok(self.picked.borrow().clone())))
    }
    fn events(&self) -> &Events<VirtualDisplayInfo> {
        &self.events
    }
}
