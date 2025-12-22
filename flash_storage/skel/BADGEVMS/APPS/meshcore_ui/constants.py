import builtins

builtins.SCREEN_PEOPLE   = 0 # contacts, but only companions
builtins.SCREEN_CHANNELS = 1
builtins.SCREEN_CONTACTS = 2 # all other contacts
builtins.SCREEN_FOO      = 3 # maybe map, but that might be unfeasible
builtins.SCREEN_BAR      = 4 # have to think of something useful, maybe advanced/raw RX LOG display?
builtins.SCREEN_SETTINGS = 5


# stolen from https://github.com/meshcore-dev/MeshCore/blob/main/examples/companion_radio/MyMesh.cpp
# ignore https://github.com/meshcore-dev/MeshCore/wiki/Companion-Radio-Protocol, it is very incomplete!
builtins.CMD_APP_START                =  1
builtins.CMD_SEND_TXT_MSG             =  2
builtins.CMD_SEND_CHANNEL_TXT_MSG     =  3
builtins.CMD_GET_CONTACTS             =  4  # with optional 'since' (for efficient sync)
builtins.CMD_GET_DEVICE_TIME          =  5
builtins.CMD_SET_DEVICE_TIME          =  6
builtins.CMD_SEND_SELF_ADVERT         =  7
builtins.CMD_SET_ADVERT_NAME          =  8
builtins.CMD_ADD_UPDATE_CONTACT       =  9
builtins.CMD_SYNC_NEXT_MESSAGE        = 10
builtins.CMD_SET_RADIO_PARAMS         = 11
builtins.CMD_SET_RADIO_TX_POWER       = 12
builtins.CMD_RESET_PATH               = 13
builtins.CMD_SET_ADVERT_LATLON        = 14
builtins.CMD_REMOVE_CONTACT           = 15
builtins.CMD_SHARE_CONTACT            = 16
builtins.CMD_EXPORT_CONTACT           = 17
builtins.CMD_IMPORT_CONTACT           = 18
builtins.CMD_REBOOT                   = 19
builtins.CMD_GET_BATT_AND_STORAGE     = 20  # was CMD_GET_BATTERY_VOLTAGE
builtins.CMD_SET_TUNING_PARAMS        = 21
builtins.CMD_DEVICE_QUERY             = 22  # typo fixed: QEURY -> QUERY
builtins.CMD_EXPORT_PRIVATE_KEY       = 23
builtins.CMD_IMPORT_PRIVATE_KEY       = 24
builtins.CMD_SEND_RAW_DATA            = 25
builtins.CMD_SEND_LOGIN               = 26
builtins.CMD_SEND_STATUS_REQ          = 27
builtins.CMD_HAS_CONNECTION           = 28
builtins.CMD_LOGOUT                   = 29  # 'Disconnect'
builtins.CMD_GET_CONTACT_BY_KEY       = 30
builtins.CMD_GET_CHANNEL              = 31
builtins.CMD_SET_CHANNEL              = 32
builtins.CMD_SIGN_START               = 33
builtins.CMD_SIGN_DATA                = 34
builtins.CMD_SIGN_FINISH              = 35
builtins.CMD_SEND_TRACE_PATH          = 36
builtins.CMD_SET_DEVICE_PIN           = 37
builtins.CMD_SET_OTHER_PARAMS         = 38
builtins.CMD_SEND_TELEMETRY_REQ       = 39  # can deprecate this
builtins.CMD_GET_CUSTOM_VARS          = 40
builtins.CMD_SET_CUSTOM_VAR           = 41
builtins.CMD_GET_ADVERT_PATH          = 42
builtins.CMD_GET_TUNING_PARAMS        = 43
# NOTE: CMD range 44..49 parked, potentially for WiFi operations
builtins.CMD_SEND_BINARY_REQ          = 50
builtins.CMD_FACTORY_RESET            = 51
builtins.CMD_SEND_PATH_DISCOVERY_REQ  = 52
builtins.CMD_SET_FLOOD_SCOPE          = 54  # v8+
builtins.CMD_SEND_CONTROL_DATA        = 55  # v8+
builtins.CMD_GET_STATS                = 56  # v8+, second byte is stats type

# Stats sub-types for CMD_GET_STATS
builtins.STATS_TYPE_CORE              =  0
builtins.STATS_TYPE_RADIO             =  1
builtins.STATS_TYPE_PACKETS           =  2

builtins.RESP_OK                      =  0
builtins.RESP_ERR                     =  1
builtins.RESP_CONTACTS_START          =  2  # first reply to CMD_GET_CONTACTS
builtins.RESP_CONTACT                 =  3  # multiple of these (after CMD_GET_CONTACTS)
builtins.RESP_END_OF_CONTACTS         =  4  # last reply to CMD_GET_CONTACTS
builtins.RESP_SELF_INFO               =  5  # reply to CMD_APP_START
builtins.RESP_SENT                    =  6  # reply to CMD_SEND_TXT_MSG
builtins.RESP_CONTACT_MSG_RECV        =  7  # a reply to CMD_SYNC_NEXT_MESSAGE (ver < 3)
builtins.RESP_CHANNEL_MSG_RECV        =  8  # a reply to CMD_SYNC_NEXT_MESSAGE (ver < 3)
builtins.RESP_CURR_TIME               =  9  # a reply to CMD_GET_DEVICE_TIME
builtins.RESP_NO_MORE_MESSAGES        = 10  # a reply to CMD_SYNC_NEXT_MESSAGE
builtins.RESP_EXPORT_CONTACT          = 11
builtins.RESP_BATT_AND_STORAGE        = 12  # a reply to a CMD_GET_BATT_AND_STORAGE
builtins.RESP_DEVICE_INFO             = 13  # a reply to CMD_DEVICE_QEURY
builtins.RESP_PRIVATE_KEY             = 14  # a reply to CMD_EXPORT_PRIVATE_KEY
builtins.RESP_DISABLED                = 15
builtins.RESP_CONTACT_MSG_RECV_V3     = 16  # a reply to CMD_SYNC_NEXT_MESSAGE (ver >= 3)
builtins.RESP_CHANNEL_MSG_RECV_V3     = 17  # a reply to CMD_SYNC_NEXT_MESSAGE (ver >= 3)
builtins.RESP_CHANNEL_INFO            = 18  # a reply to CMD_GET_CHANNEL
builtins.RESP_SIGN_START              = 19
builtins.RESP_SIGNATURE               = 20
builtins.RESP_CUSTOM_VARS             = 21
builtins.RESP_ADVERT_PATH             = 22
builtins.RESP_TUNING_PARAMS           = 23
builtins.RESP_STATS                   = 24   # v8+, second byte is stats type

builtins.PUBLIC_GROUP_PSK = bytes.fromhex(b"8b3387e9c5cdea6ac9e5edbaa115cd72")

# these are _pushed_ to client app at any time
builtins.PUSH_ADVERT                  = 0x80
builtins.PUSH_PATH_UPDATED            = 0x81
builtins.PUSH_SEND_CONFIRMED          = 0x82
builtins.PUSH_MSG_WAITING             = 0x83
builtins.PUSH_RAW_DATA                = 0x84
builtins.PUSH_LOGIN_SUCCESS           = 0x85
builtins.PUSH_LOGIN_FAIL              = 0x86
builtins.PUSH_STATUS_RESPONSE         = 0x87
builtins.PUSH_LOG_RX_DATA             = 0x88
builtins.PUSH_TRACE_DATA              = 0x89
builtins.PUSH_NEW_ADVERT              = 0x8A
builtins.PUSH_TELEMETRY_RESPONSE      = 0x8B
builtins.PUSH_BINARY_RESPONSE         = 0x8C
builtins.PUSH_PATH_DISCOVERY_RESPONSE = 0x8D
builtins.PUSH_CONTROL_DATA            = 0x8E   # v8+

builtins.ERR_UNSUPPORTED_CMD          =  1
builtins.ERR_NOT_FOUND                =  2
builtins.ERR_TABLE_FULL               =  3
builtins.ERR_BAD_STATE                =  4
builtins.ERR_FILE_IO_ERROR            =  5
builtins.ERR_ILLEGAL_ARG              =  6

# added from https://github.com/meshcore-dev/MeshCore/wiki/Companion-Radio-Protocol#constants
builtins.ADV_TYPE_NONE                =  0
builtins.ADV_TYPE_CHAT                =  1
builtins.ADV_TYPE_REPEATER            =  2
builtins.ADV_TYPE_ROOM                =  3

builtins.TXT_TYPE_PLAIN               =  0 # a plain text message
builtins.TXT_TYPE_CLI_DATA            =  1 # a CLI command
builtins.TXT_TYPE_SIGNED_PLAIN        =  2  # plain text, signed by sender

# from BadgeVMS
builtins.WINDOW_FLAG_NONE            =       0
builtins.WINDOW_FLAG_FULLSCREEN      = (1 << 0)  # Only one fullscreen application can run at a tim
builtins.WINDOW_FLAG_ALWAYS_ON_TOP   = (1 << 1)  # Does not apply to fullscreen apps
builtins.WINDOW_FLAG_UNDECORATED     = (1 << 2)  # Create a floating window
builtins.WINDOW_FLAG_MAXIMIZED       = (1 << 3)  # Create an application window of the maximum size
builtins.WINDOW_FLAG_MAXIMIZED_LEFT  = (1 << 4)  # Create a window and have it cover the whole left of the screen
builtins.WINDOW_FLAG_MAXIMIZED_RIGHT = (1 << 5)  # Create a window and have it cover the whole right of the screen
builtins.WINDOW_FLAG_DOUBLE_BUFFERED = (1 << 6)  # Create a double buffered window
builtins.WINDOW_FLAG_LOW_PRIORITY    = (1 << 7)  # Don't elevate my priority, even if I'm fullscreen
builtins.WINDOW_FLAG_FLIP_HORIZONTAL = (1 << 8)  # Flip my window horizontally
builtins.WINDOW_FLAG_FLIP_VERTICAL   = (1 << 9)  # Flip my window vertically
