# Rust registers the plugin by class name, and Tauri calls its commands by reflection.
-keep class org.vistta.deviceengine.DeviceEnginePlugin { *; }
-keep class org.vistta.deviceengine.KeyArgs { *; }
-keep class org.vistta.deviceengine.TrustArgs { *; }
