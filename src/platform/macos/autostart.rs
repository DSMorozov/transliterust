//! Login item (slice S7), through `SMAppService.mainApp`.
//!
//! Nothing is stored by the application: the state is read from the system each time.
//! Registering works only when running from the application bundle.

use objc2_service_management::{SMAppService, SMAppServiceStatus};

const NEEDS_APPROVAL: &str = "allow transliterust in System Settings > General > Login Items";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoginState {
    Off,
    On,
    /// Registered, but the user has switched it off in System Settings.
    NeedsApproval,
}

/// The system service, separated so that the decisions can be tested without registering.
trait LoginService {
    fn state(&self) -> LoginState;
    fn register(&self) -> Result<(), String>;
    fn unregister(&self) -> Result<(), String>;
}

struct MainApp;

impl LoginService for MainApp {
    fn state(&self) -> LoginState {
        // SAFETY: plain calls without arguments.
        let status = unsafe { SMAppService::mainAppService().status() };
        match status {
            SMAppServiceStatus::Enabled => LoginState::On,
            SMAppServiceStatus::RequiresApproval => LoginState::NeedsApproval,
            // Not registered, or not found (never registered).
            _ => LoginState::Off,
        }
    }

    fn register(&self) -> Result<(), String> {
        // SAFETY: plain call without arguments.
        unsafe { SMAppService::mainAppService().registerAndReturnError() }
            .map_err(|error| error.localizedDescription().to_string())
    }

    fn unregister(&self) -> Result<(), String> {
        // SAFETY: plain call without arguments.
        unsafe { SMAppService::mainAppService().unregisterAndReturnError() }
            .map_err(|error| error.localizedDescription().to_string())
    }
}

fn set(service: &dyn LoginService, on: bool) -> Result<(), String> {
    match (on, service.state()) {
        (true, LoginState::On) | (false, LoginState::Off) => Ok(()),
        (true, LoginState::NeedsApproval) => Err(NEEDS_APPROVAL.into()),
        (true, LoginState::Off) => {
            let registered = service.register();
            match service.state() {
                LoginState::NeedsApproval => Err(NEEDS_APPROVAL.into()),
                _ => registered,
            }
        }
        (false, _) => service.unregister(),
    }
}

/// True if the application will start at login.
pub fn is_login_item() -> bool {
    MainApp.state() == LoginState::On
}

/// Registers or unregisters the login item. The error text is for the settings panel.
pub fn set_login_item(on: bool) -> Result<(), String> {
    set(&MainApp, on)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    struct Fake {
        state: Cell<LoginState>,
        after_register: LoginState,
        fail: bool,
        calls: RefCell<Vec<&'static str>>,
    }

    impl Fake {
        fn new(state: LoginState) -> Self {
            Self {
                state: Cell::new(state),
                after_register: LoginState::On,
                fail: false,
                calls: RefCell::default(),
            }
        }

        fn call(&self, name: &'static str, next: LoginState) -> Result<(), String> {
            self.calls.borrow_mut().push(name);
            if self.fail {
                return Err("refused".into());
            }
            self.state.set(next);
            Ok(())
        }
    }

    impl LoginService for Fake {
        fn state(&self) -> LoginState {
            self.state.get()
        }

        fn register(&self) -> Result<(), String> {
            self.call("register", self.after_register)
        }

        fn unregister(&self) -> Result<(), String> {
            self.call("unregister", LoginState::Off)
        }
    }

    #[test]
    fn switches_on_and_off() {
        let fake = Fake::new(LoginState::Off);
        assert_eq!(set(&fake, true), Ok(()));
        assert_eq!(set(&fake, false), Ok(()));
        assert_eq!(*fake.calls.borrow(), ["register", "unregister"]);
    }

    #[test]
    fn nothing_to_do_calls_nothing() {
        for (state, on) in [(LoginState::On, true), (LoginState::Off, false)] {
            let fake = Fake::new(state);
            assert_eq!(set(&fake, on), Ok(()));
            assert!(fake.calls.borrow().is_empty());
        }
    }

    #[test]
    fn missing_approval_is_explained() {
        let waiting = Fake::new(LoginState::NeedsApproval);
        assert_eq!(set(&waiting, true), Err(NEEDS_APPROVAL.to_string()));
        assert!(waiting.calls.borrow().is_empty());
        assert_eq!(set(&waiting, false), Ok(()));
        assert_eq!(*waiting.calls.borrow(), ["unregister"]);

        let fresh = Fake {
            after_register: LoginState::NeedsApproval,
            ..Fake::new(LoginState::Off)
        };
        assert_eq!(set(&fresh, true), Err(NEEDS_APPROVAL.to_string()));
    }

    #[test]
    fn system_errors_are_passed_on() {
        for (state, on) in [(LoginState::Off, true), (LoginState::On, false)] {
            let fake = Fake {
                fail: true,
                ..Fake::new(state)
            };
            assert_eq!(set(&fake, on), Err("refused".to_string()));
        }
    }
}
