//! Uses the locked IronRDP/SSPI mechanism to verify handshake parameters and the actual display control encoding.
//!
//! @author kongweiguang

#[path = "../src/connections/rdp_embedded/config.rs"]
mod config;

use config::connector_config;
use ironrdp_connector::{
    ClientConnector, ClientConnectorState, Credentials, Sequence,
    sspi::{AuthIdentity, AuthIdentityBuffers, Username},
};
use ironrdp_core::{WriteBuf, decode, encode_vec};
use ironrdp_displaycontrol::pdu::{DisplayControlCapabilities, DisplayControlPdu};
use ironrdp_pdu::{
    mcs::ConnectInitial,
    nego::SecurityProtocol,
    rdp::capability_sets::{
        BitmapCodecs, CODEC_ID_REMOTEFX, CodecId, CodecProperty, RemoteFxContainer,
    },
    x224::{X224, X224Data},
};
use kerminal_application::connections::rdp_session::RdpSessionTarget;
use kerminal_domain::{connections::HostEndpoint, identity::HostId};
use kerminal_infrastructure::connections::rdp_embedded::channels::display_control_layout;

/// The target is used only for local encoding purposes. It does not access any networks, nor does it read any actual credentials.
fn target(username: &str, scale_percent: u16) -> RdpSessionTarget {
    RdpSessionTarget {
        host_id: HostId::new(),
        host_name: "test".to_owned(),
        endpoint: HostEndpoint {
            host: "localhost".to_owned(),
            port: 3389,
            username: username.to_owned(),
        },
        password: None,
        initial_width: 1280,
        initial_height: 720,
        scale_percent,
        shared_folders: Vec::new(),
    }
}

/// The current canvas uses the local cursor. Disabling software synthesis helps prevent the appearance of two pointers on the screen.
#[test]
fn rdp_connector_keeps_local_pointer_without_software_composition() {
    let config = connector_config(target("user", 100)).expect("connector config");
    assert!(!config.enable_server_pointer);
    assert!(!config.pointer_software_rendering);
}

/// Even after encoding, it still retains the ability to be decoded by the upstream RemoteFX clients. Additionally, it allows the server to use lossy bitmaps.
#[test]
fn rdp_connector_encodes_remotefx_client_capability() {
    let config = connector_config(target("user", 100)).expect("connector config");
    let bitmap = config.bitmap.expect("bitmap config");
    assert!(bitmap.lossy_compression);
    let encoded = encode_vec(&bitmap.codecs).expect("encode bitmap codecs");
    let decoded: BitmapCodecs = decode(&encoded).expect("decode bitmap codecs");
    assert!(decoded.0.iter().any(|codec| {
        CodecId::from_u8(codec.id) == Some(CODEC_ID_REMOTEFX)
            && matches!(
                codec.property,
                CodecProperty::RemoteFx(RemoteFxContainer::ClientContainer(_))
            )
    }));
}

/// The layout of the upstream monitor uses the same scaling level, to avoid inconsistencies between handshaking and window scaling DPIs.
#[test]
fn rdp_connector_and_displaycontrol_use_matching_valid_scale_factors() {
    for (desktop, device) in [(100, 100), (125, 100), (150, 140), (200, 180)] {
        let config = connector_config(target("user", desktop)).expect("connector config");
        assert_eq!(config.desktop_scale_factor, u32::from(desktop));
        // In connector 0.12, the value “None” is encoded as 100. It’s necessary to verify the actual value of the wire instead of relying on the “Option” setting.
        assert_eq!(config.device_scale_factor.unwrap_or(100), device);
        // It directly drives the processing of upstream Basic Settings data and decodes any errors encountered in the GCC process. Instead of simply checking the configuration objects alone.
        let mut connector =
            ClientConnector::new(config, "127.0.0.1:12345".parse().expect("local address"));
        connector.state = ClientConnectorState::BasicSettingsExchangeSendInitial {
            selected_protocol: SecurityProtocol::HYBRID,
        };
        let mut output = WriteBuf::new();
        connector.step_no_input(&mut output).expect("encode GCC");
        let packet: X224<X224Data<'_>> = decode(output.filled()).expect("decode X224 packet");
        let initial: ConnectInitial = decode(packet.0.data.as_ref()).expect("decode GCC");
        let core = &initial
            .conference_create_request
            .gcc_blocks()
            .core
            .optional_data;
        assert_eq!(core.desktop_scale_factor, Some(u32::from(desktop)));
        assert_eq!(core.device_scale_factor, Some(device));
        let pdu = DisplayControlPdu::MonitorLayout(
            display_control_layout(1280, 720, desktop).expect("monitor layout"),
        );
        let decoded: DisplayControlPdu =
            decode(&encode_vec(&pdu).expect("encode")).expect("decode display control layout");
        let DisplayControlPdu::MonitorLayout(layout) = decoded else {
            panic!("expected monitor layout");
        };
        assert_eq!(
            layout.monitors()[0].desktop_scale_factor(),
            Some(u32::from(desktop))
        );
        assert_eq!(
            layout.monitors()[0]
                .device_scale_factor()
                .map(|factor| factor.value()),
            Some(device)
        );
        let constrained = display_control_layout(8192, 8192, desktop)
            .expect("large monitor layout")
            .fit_to_capabilities(&DisplayControlCapabilities::single_monitor())
            .expect("fit server limits");
        assert!(constrained.desktop_size().0 < 8192);
        assert_eq!(
            constrained.monitors()[0].desktop_scale_factor(),
            Some(u32::from(desktop))
        );
        assert_eq!(
            constrained.monitors()[0]
                .device_scale_factor()
                .map(|factor| factor.value()),
            Some(device)
        );
    }
}

/// Verified that the username is still processed through both Connector and SSPI protocols, ensuring that both identity and password information are preserved after conversion.
#[test]
fn rdp_credentials_preserve_down_level_upn_and_plain_names() {
    for (input, expected_user, expected_domain) in [
        (r".\user", "user", "."),
        (r"DOMAIN\user", "user", "DOMAIN"),
        ("user@example.com", "user@example.com", ""),
        ("user", "user", ""),
        (
            r"MicrosoftAccount\user@example.com",
            "user@example.com",
            "MicrosoftAccount",
        ),
    ] {
        for expected_password in ["", "一次性密码-123"] {
            let mut request = target(input, 100);
            request.password = Some(zeroize::Zeroizing::new(expected_password.to_owned()));
            let config = connector_config(request).expect("connector config");
            let Credentials::UsernamePassword { username, password } = config.credentials else {
                panic!("expected password credentials");
            };
            let identity = AuthIdentity {
                username: Username::new(&username, config.domain.as_deref())
                    .expect("SSPI username"),
                password: password.into(),
            };
            let buffers: AuthIdentityBuffers = identity.into();
            assert_eq!(buffers.user.to_string(), expected_user, "{input}");
            assert_eq!(buffers.domain.to_string(), expected_domain, "{input}");
            assert_eq!(
                buffers.password.as_ref().as_ref().to_string(),
                expected_password
            );
        }
    }
}
